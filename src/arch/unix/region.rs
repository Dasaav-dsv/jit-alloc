#![cfg(all(
    not(miri),
    any(target_os = "linux", target_os = "freebsd", target_os = "netbsd")
))]

use core::{ffi::c_void, mem, ptr};

use alloc::vec::Vec;
use libc::{_SC_PAGESIZE, RLIM_INFINITY, RLIMIT_AS, getrlimit, sysconf};

use crate::{
    AddrBounds,
    error::{OsError, OsResult},
};

mod bsdlike;
mod linux;

pub fn free_region_iter(
    addr_bounds: AddrBounds,
    size: usize,
) -> OsResult<impl Iterator<Item = OsResult<*mut c_void>>> {
    FreeRegionIter::new(addr_bounds, size)
}

struct FreeRegionIter {
    regions: Vec<(usize, usize)>,

    low_addr: usize,
    high_addr: usize,
    size: usize,

    va_min: usize,
    va_max: usize,
    page_size: usize,

    #[cfg(target_os = "linux")]
    maps: Vec<u8>,
}

impl FreeRegionIter {
    fn new((low_addr, high_addr): AddrBounds, size: usize) -> OsResult<Self> {
        let (va_min, va_max) = va_limits()?;
        let page_size = unsafe { sysconf(_SC_PAGESIZE) as usize };

        if !size.is_multiple_of(page_size) {
            return Err(OsError::other("size is not a multiple of page size"));
        }

        let low_addr = low_addr.get().max(va_min);
        let high_addr = high_addr.get().min(va_max);

        Ok(Self {
            regions: Vec::new(),
            low_addr,
            high_addr,
            size,
            va_min,
            va_max,
            page_size,
            #[cfg(target_os = "linux")]
            maps: Vec::new(),
        })
    }

    fn next_region(&mut self) -> OsResult<Option<(usize, usize)>> {
        self.regions.clear();

        self.fetch_regions()?;

        self.regions.sort_by_key(|(_, high)| *high);

        let last = self
            .regions
            .partition_point(|(low, _)| *low < self.high_addr)
            .saturating_add(1)
            .min(self.regions.len());

        let first = self.regions[..last]
            .partition_point(|(_, high)| *high < self.low_addr)
            .saturating_sub(1);

        let next = self.regions[first..last].windows(2).find_map(|w| {
            let start = w[0].1.max(self.low_addr);
            let end = w[1].0.min(self.high_addr);
            let region_size = end.saturating_sub(start);
            (region_size >= self.size).then_some((start, end))
        });

        Ok(next)
    }
}

impl Iterator for FreeRegionIter {
    type Item = OsResult<*mut c_void>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.low_addr >= self.high_addr {
            return None;
        }

        self.next_region().transpose().map(|next_region| {
            let (low, _) = next_region?;
            let ptr = ptr::without_provenance_mut(low);
            self.low_addr = low.saturating_add(self.page_size).min(self.va_max);
            Ok(ptr)
        })
    }
}

fn va_limits() -> OsResult<(usize, usize)> {
    // Very likely above what the arch actually supports.
    // This is the largest possible address supported by Rust due to pointer
    // subtraction rules.
    const VA_MAX: usize = isize::MAX as usize;

    let page_size = unsafe { sysconf(_SC_PAGESIZE) as usize };

    let mut low_addr = page_size;

    #[cfg(target_os = "linux")]
    if let Some(min_addr) = linux::mmap_min_addr() {
        low_addr = low_addr.max(min_addr);
    }

    // Even when `mmap_min_addr` is 0 don't allow a null address to be used.
    low_addr = low_addr.max(page_size).next_multiple_of(page_size);

    let mut high_addr = VA_MAX - page_size + 1;

    // This value may change with calls to `setrlimit/prlimit`.
    let rlimit_as = unsafe {
        let mut address_space = mem::zeroed();
        getrlimit(RLIMIT_AS, &mut address_space);
        address_space.rlim_cur
    };

    if rlimit_as != RLIM_INFINITY {
        // Assume `VA_MAX <= u64::MAX` and round down to the page size.
        let rlimit_as_aligned = rlimit_as & (page_size as u64).wrapping_neg();
        high_addr = rlimit_as_aligned.min(high_addr as u64) as usize;
    }

    if high_addr > low_addr {
        Ok((low_addr, high_addr))
    } else {
        Err(OsError::other("invalid virtual address limits"))
    }
}
