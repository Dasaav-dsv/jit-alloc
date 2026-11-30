#![cfg(target_os = "linux")]

use core::ffi::{CStr, c_void};

use alloc::vec::Vec;
use libc::{EINTR, O_CLOEXEC, O_RDONLY, open, read};

use crate::{
    arch::unix::{last_os_error, region::FreeRegionIter},
    error::{OsResult, os::err_if::os_err_if},
    num::Unsigned,
};

impl FreeRegionIter {
    pub fn fetch_regions(&mut self) -> OsResult<()> {
        read_all_out(c"/proc/self/maps", &mut self.maps)?;

        self.regions.push((0, self.va_min));
        self.regions
            .extend(self.maps.split(|c| *c == b'\n').map_while(|line| {
                let dash = line.iter().position(|c| *c == b'-')?;
                let end = line[dash..].iter().position(|c| *c == b' ')? + dash;

                let low_addr: usize = parse(&line[..dash], 16)?;
                let high_addr: usize = parse(&line[dash + 1..end], 16)?;

                Some((low_addr, high_addr))
            }));

        self.regions.push((self.va_max, usize::MAX));

        Ok(())
    }
}

pub fn mmap_min_addr() -> Option<usize> {
    let min_addr = read_all(c"/proc/sys/vm/mmap_min_addr").ok()?;
    parse(min_addr.trim_ascii_end(), 10)
}

pub fn read_all(path: &CStr) -> OsResult<Vec<u8>> {
    let mut out = Vec::new();
    read_all_out(path, &mut out)?;
    Ok(out)
}

fn read_all_out(path: &CStr, out: &mut Vec<u8>) -> OsResult<()> {
    const BLOCK_SIZE: usize = 512;

    let fd = unsafe { os_err_if!(open(path.as_ptr(), O_RDONLY | O_CLOEXEC) == -1)? };
    out.clear();

    loop {
        let mut buf = out.spare_capacity_mut();

        if buf.len() < BLOCK_SIZE {
            let buf_len = buf.len();
            out.reserve(BLOCK_SIZE - buf_len);
            buf = out.spare_capacity_mut();
        }

        let res = unsafe { os_err_if!(read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) < 0) };

        match res {
            Ok(0) => {
                break;
            }
            Ok(count @ 1..) => unsafe {
                assert!(count as usize <= buf.len(), "buffer overflow");
                let new_len = out.len().strict_add(count as usize);

                out.set_len(new_len);
                out.reserve(BLOCK_SIZE);
            },
            Err(e) if e.code() != Some(EINTR) => {
                return Err(e);
            }
            _ => {}
        }
    }

    Ok(())
}

fn parse<T: Unsigned>(ascii: &[u8], base: T) -> Option<T> {
    let mut total = T::ZERO;

    for c in ascii {
        let digit = match c.to_ascii_lowercase() {
            b'0'..=b'9' => T::try_from(*c - b'0').unwrap(),
            b'a'..=b'z' => T::try_from(*c - b'a' + 10).unwrap(),
            _ => return None,
        };

        if digit >= base {
            return None;
        }

        total = total.checked_mul(base)?.checked_add(digit)?;
    }

    (!ascii.is_empty()).then_some(total)
}
