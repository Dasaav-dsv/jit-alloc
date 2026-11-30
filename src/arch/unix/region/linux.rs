#![cfg(target_os = "linux")]

use core::{
    ffi::{CStr, c_void},
    mem, ptr,
};

use alloc::vec::Vec;
use libc::{
    _SC_PAGESIZE, EINTR, O_CLOEXEC, O_RDONLY, RLIM_INFINITY, RLIMIT_AS, getrlimit, open, read,
    sysconf,
};

use crate::{
    AddrBounds,
    arch::unix::last_os_error,
    error::{OsError, OsResult, os::err_if::os_err_if},
    num::Unsigned,
};

struct FreeRegionIter {
    va_min: usize,
    va_max: usize,

    low_addr: usize,
    high_addr: usize,
    size: usize,

    maps: Vec<u8>,
    regions: Vec<(usize, usize)>,
}

pub fn free_region_iter(
    addr_bounds: AddrBounds,
    size: usize,
) -> OsResult<impl Iterator<Item = OsResult<*mut c_void>>> {
    FreeRegionIter::new(addr_bounds, size)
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
            va_min,
            va_max,
            low_addr,
            high_addr,
            size,
            maps: Vec::new(),
            regions: Vec::new(),
        })
    }

    fn next_region(&mut self) -> OsResult<Option<(usize, usize)>> {
        read_all_out(c"/proc/self/maps", &mut self.maps)?;

        self.regions.clear();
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
            let start = w[0].1;
            let end = w[1].0;
            let region_size = w[1].0.saturating_sub(w[0].1);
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
            let (low, high) = next_region?;
            let ptr = ptr::without_provenance_mut(low);
            self.low_addr = high; // low.saturating_add(self.size).min(self.va_max);
            Ok(ptr)
        })
    }
}

fn va_limits() -> OsResult<(usize, usize)> {
    // Very likely above what the arch actually supports.
    // This is the largest possible address supported by Rust due to pointer
    // subtraction rules.
    const VA_MAX: usize = isize::MAX as usize;

    // Value recommended by most kernel documentation (fallback).
    let mut low_addr = 64 * 1024;

    if let Ok(min_addr) = read_all(c"/proc/sys/vm/mmap_min_addr")
        && let Some(min_addr) = parse(min_addr.trim_ascii_end(), 10)
    {
        low_addr = min_addr;
    }

    let page_size = unsafe { sysconf(_SC_PAGESIZE) as usize };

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

fn read_all(path: &CStr) -> OsResult<Vec<u8>> {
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
