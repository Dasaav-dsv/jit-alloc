#![cfg(any(target_os = "freebsd", target_os = "netbsd"))]

use core::{ffi::c_void, slice};

use libc::{free, getpid, kinfo_getvmmap};

use crate::{
    arch::unix::region::FreeRegionIter,
    error::{OsResult, os::err_if::os_err_if},
};

impl FreeRegionIter {
    pub fn fetch_regions(&mut self) -> OsResult<()> {
        self.regions.push((0, self.va_min));

        unsafe {
            let pid = getpid();

            let mut count = 0;
            let ptr = os_err_if!(kinfo_getvmmap(pid, &mut count).is_null())?;

            {
                let entries = slice::from_raw_parts(ptr, count as usize);
                self.regions.extend(
                    entries
                        .iter()
                        .map(|entry| (entry.kve_start as usize, entry.kve_end as usize)),
                );
            }

            free(ptr as *mut c_void);
        }

        self.regions.push((self.va_max, usize::MAX));

        Ok(())
    }
}
