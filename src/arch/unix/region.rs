#![cfg(not(miri))]

use core::ffi::c_void;

use crate::{AddrBounds, error::OsResult};

mod linux;

pub fn free_region_iter(
    _addr_bounds: AddrBounds,
    _size: usize,
) -> OsResult<impl Iterator<Item = OsResult<*mut c_void>>> {
    cfg_select! {
        target_os = "linux" => linux::free_region_iter(_addr_bounds, _size),
        _ => Ok([].into_iter()),
    }
}
