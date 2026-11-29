#![cfg(any(test, all(windows, not(miri))))]
#![allow(clippy::unnecessary_cast, clippy::useless_conversion)]

use core::{ffi::c_void, mem, num::NonZero, ptr};

use crate::{
    AddrBounds,
    arch::windows::ffi::{
        CloseHandle, CreateFileMappingW, DWORD, FARPROC, FILE_MAP_EXECUTE, FILE_MAP_READ,
        FILE_MAP_WRITE, GetCurrentProcess, GetLastError, GetModuleHandleW, GetProcAddress,
        GetSystemInfo, INVALID_HANDLE_VALUE, LPCVOID, LPCWSTR, LPSECURITY_ATTRIBUTES,
        MEM_ADDRESS_REQUIREMENTS, MEM_EXTENDED_PARAMETER, MEM_EXTENDED_PARAMETER_UNION,
        MapViewOfFile, MapViewOfFile3, MemExtendedParameterAddressRequirements, PAGE_EXECUTE_READ,
        PAGE_EXECUTE_READWRITE, PVOID, SYSTEM_INFO, UnmapViewOfFile, WCHAR,
    },
    error::{OsResult, OsResultExt, os::err_if::os_err_if},
};

mod ffi;

/// Returns the last error set by an OS function.
pub fn last_os_error() -> Option<NonZero<i32>> {
    unsafe { NonZero::new(GetLastError() as i32) }
}

/// Returns the minimum virtual memory allocation granularity.
pub fn granularity() -> usize {
    system_info().dwAllocationGranularity as usize
}

fn system_info() -> SYSTEM_INFO {
    unsafe {
        let mut info = mem::zeroed();
        GetSystemInfo(&mut info);
        info
    }
}

/// Allocates a read-execute and a read-write mapping pointing to the same memory.
///
/// The mappings may overlap and `pthread_jit_write_protect_np` must be called before
/// writing to the mapping on macOS.
///
/// # Safety
///
/// `size` must be a multiple of the value returned by [`granularity`].
pub unsafe fn map_rx_rw(size: usize) -> OsResult<Option<(*const u8, *mut u8)>> {
    unsafe {
        let mapping = os_err_if!(
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                LPSECURITY_ATTRIBUTES::default(),
                PAGE_EXECUTE_READWRITE,
                ((size as u64) >> 32) as DWORD,
                size as DWORD,
                LPCWSTR::default(),
            )
            .is_null()
        )?;

        // Setting `dwNumberOfBytesToMap` to 0 maps the entire file.
        let rx =
            os_err_if!(MapViewOfFile(mapping, FILE_MAP_READ | FILE_MAP_EXECUTE, 0, 0, 0).is_null())
                .chain_err_with(|| os_err_if!(CloseHandle(mapping) == 0))?;

        let rw =
            os_err_if!(MapViewOfFile(mapping, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0).is_null())
                .chain_err_with(|| os_err_if!(UnmapViewOfFile(rx) == 0))
                .chain(
                    // The mapping handle is closed regardless.
                    os_err_if!(CloseHandle(mapping) == 0),
                )?;

        Ok(Some((rx as *const u8, rw as *mut u8)))
    }
}

/// Allocates a read-execute and a read-write mapping pointing to the same memory
/// in the provided address range.
///
/// The mappings may overlap and `pthread_jit_write_protect_np` must be called before
/// writing to the mapping on macOS.
///
/// # Safety
///
/// `size` must be a multiple of the value returned by [`granularity`].
pub unsafe fn map_rx_rw_in(
    size: usize,
    (low_addr, high_addr): AddrBounds,
) -> OsResult<Option<(*const u8, *mut u8)>> {
    unsafe {
        let module_name = b"kernelbase.dll\0".map(|c| c as WCHAR);

        let kernelbase = os_err_if!(GetModuleHandleW(module_name.as_ptr()).is_null())?;
        let map_view_of_file3 = mem::transmute::<FARPROC, MapViewOfFile3>(os_err_if!(
            GetProcAddress(kernelbase, c"MapViewOfFile3".as_ptr()).is_none()
        )?);

        let mapping = os_err_if!(
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                LPSECURITY_ATTRIBUTES::default(),
                PAGE_EXECUTE_READWRITE,
                ((size as u64) >> 32) as DWORD,
                size as DWORD,
                LPCWSTR::default(),
            )
            .is_null()
        )?;

        let system_info = system_info();

        let min_addr = system_info.lpMinimumApplicationAddress.addr();
        let low_addr = low_addr.get().max(min_addr);

        let max_addr = system_info.lpMaximumApplicationAddress.addr();
        let high_addr = high_addr.get().min(max_addr + 1);

        if low_addr > high_addr
            || high_addr - low_addr + 1 < system_info.dwAllocationGranularity as usize
        {
            return Ok(None);
        }

        let mut addr_reqs = MEM_ADDRESS_REQUIREMENTS {
            LowestStartingAddress: ptr::without_provenance_mut(low_addr),
            HighestEndingAddress: ptr::without_provenance_mut(high_addr - 1),
            Alignment: 0,
        };

        let mut extended_parameter = MEM_EXTENDED_PARAMETER {
            Type: MemExtendedParameterAddressRequirements,
            Union: MEM_EXTENDED_PARAMETER_UNION {
                Pointer: &raw mut addr_reqs as PVOID,
            },
        };

        let rx = os_err_if!(
            map_view_of_file3(
                mapping,
                GetCurrentProcess(),
                ptr::null_mut::<c_void>(),
                0,
                0,
                0,
                PAGE_EXECUTE_READ,
                &mut extended_parameter,
                1,
            )
            .is_null()
        )
        .chain_err_with(|| os_err_if!(CloseHandle(mapping) == 0))?;

        let rw =
            os_err_if!(MapViewOfFile(mapping, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0).is_null())
                .chain_err_with(|| os_err_if!(UnmapViewOfFile(rx) == 0))
                .chain(
                    // The mapping handle is closed regardless.
                    os_err_if!(CloseHandle(mapping) == 0),
                )?;

        Ok(Some((rx as *const u8, rw as *mut u8)))
    }
}

/// Releases a read-execute and a read-write mapping pair.
///
/// # Safety
///
/// `rx_ptr` and `rw_ptr` must be both returned by a call to [`map_rx_rw`] with the same `size`.
pub unsafe fn unmap_rx_rw(rx_ptr: *const u8, rw_ptr: *mut u8, _size: usize) -> OsResult<()> {
    unsafe {
        let res = os_err_if!(UnmapViewOfFile(rx_ptr as LPCVOID) == 0);
        res.chain(unmap_rw(rx_ptr, rw_ptr, _size))?;
        Ok(())
    }
}

/// Releases the read-write portion of a read-execute and a read-write mapping pair.
///
/// # Safety
///
/// `rx_ptr` and `rw_ptr` must be both returned by a call to [`map_rx_rw`] with the same `size`.
pub unsafe fn unmap_rw(rx_ptr: *const u8, rw_ptr: *mut u8, _size: usize) -> OsResult<()> {
    unsafe {
        if rx_ptr != rw_ptr {
            os_err_if!(UnmapViewOfFile(rw_ptr as LPCVOID) == 0)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use core::{mem, num::NonZero};
    use std::{cell::RefCell, ptr, thread_local};

    use hashbrown::HashSet;
    use rustc_hash::FxBuildHasher;

    use crate::{
        arch::windows::{
            ffi::{
                ALLOCATION_GRANULARITY, FARPROC, HANDLE, LPCVOID, LPVOID, MEM_EXTENDED_PARAMETER,
                MapViewOfFile3, Os, PVOID, SIZE_T, ULONG, ULONG64,
            },
            granularity, map_rx_rw, map_rx_rw_in, unmap_rx_rw,
        },
        num::nonmax::NonMax,
    };

    #[test]
    fn test_granularity() {
        OsState::with(|| {
            assert!(granularity().is_power_of_two());
        });
    }

    #[test]
    fn test_map_rx_rw() {
        OsState::with(|| {
            let granularity = granularity();
            let (rx, rw) = unsafe { map_rx_rw(granularity).unwrap().unwrap() };

            assert_eq!(rx.align_offset(granularity), 0);
            assert_eq!(rw.align_offset(granularity), 0);

            unsafe {
                unmap_rx_rw(rx, rw, granularity).unwrap();
            }
        });
    }

    #[test]
    fn test_map_rx_rw_create_fail() {
        OsState::with(|| {
            Os::with_mut(|os| os.CreateFileMappingW = |_, _, _, _, _, _| ptr::null_mut());

            unsafe {
                let granularity = granularity();
                map_rx_rw(granularity).unwrap_err();
            }
        });
    }

    #[test]
    fn test_map_rx_rw_map_fail() {
        OsState::with(|| {
            Os::with_mut(|os| os.MapViewOfFile = |_, _, _, _, _| ptr::null_mut());

            unsafe {
                let granularity = granularity();
                map_rx_rw(granularity).unwrap_err();
            }
        });
    }

    #[test]
    fn test_map_rx_rw_map2_fail() {
        OsState::with(|| {
            Os::with_mut(|os| {
                os.MapViewOfFile = |_1, _2, _3, _4, _5| unsafe {
                    let prev = Os::with_mut(|os| {
                        let prev = os.MapViewOfFile;
                        os.MapViewOfFile = |_, _, _, _, _| ptr::null_mut();
                        prev
                    });
                    prev(_1, _2, _3, _4, _5)
                };
            });

            unsafe {
                let granularity = granularity();
                map_rx_rw(granularity).unwrap_err();
            }
        });
    }

    #[test]
    fn test_map_rx_rw_in() {
        OsState::with(|| {
            let granularity = granularity();

            let low_addr = NonZero::new(granularity).unwrap();
            let high_addr = NonMax::new(0x80000000).unwrap();

            let (rx, rw) = unsafe {
                map_rx_rw_in(granularity, (low_addr, high_addr))
                    .unwrap()
                    .unwrap()
            };

            assert_eq!(rx.align_offset(granularity), 0);
            assert_eq!(rw.align_offset(granularity), 0);

            assert!(rx.addr() <= 0x80000000 - granularity);

            unsafe {
                unmap_rx_rw(rx, rw, granularity).unwrap();
            }
        });
    }

    #[test]
    fn test_map_rx_rw_in_get_proc_fail() {
        OsState::with(|| {
            Os::with_mut(|os| os.GetProcAddress = |_, _| None);

            let granularity = granularity();

            let low_addr = NonZero::new(granularity).unwrap();
            let high_addr = NonMax::new(0x80000000).unwrap();

            unsafe {
                map_rx_rw_in(granularity, (low_addr, high_addr)).unwrap_err();
            }
        });
    }

    #[test]
    fn test_map_rx_rw_in_map_fail() {
        OsState::with(|| {
            Os::with_mut(|os| {
                os.GetProcAddress = |_, _| {
                    unsafe extern "system" fn map_view_of_file3(
                        _: HANDLE,
                        _: HANDLE,
                        _: PVOID,
                        _: ULONG64,
                        _: SIZE_T,
                        _: ULONG,
                        _: ULONG,
                        _: *mut MEM_EXTENDED_PARAMETER,
                        _: ULONG,
                    ) -> PVOID {
                        ptr::null_mut()
                    }

                    unsafe { mem::transmute::<MapViewOfFile3, FARPROC>(map_view_of_file3) }
                }
            });

            let granularity = granularity();

            let low_addr = NonZero::new(granularity).unwrap();
            let high_addr = NonMax::new(0x80000000).unwrap();

            unsafe {
                map_rx_rw_in(granularity, (low_addr, high_addr)).unwrap_err();
            }
        });
    }

    struct OsState {
        next_handle: usize,
        handles: HashSet<usize, FxBuildHasher>,
        next_map: usize,
        maps: HashSet<usize, FxBuildHasher>,
    }

    thread_local! {
        static OS_STATE: RefCell<OsState> = const {
            RefCell::new(OsState {
                next_handle: 1,
                handles: HashSet::with_hasher(FxBuildHasher),
                next_map: 1,
                maps: HashSet::with_hasher(FxBuildHasher),
            })
        };
    }

    impl OsState {
        fn with(f: impl FnOnce()) {
            Os::with_mut(|os| *os = Default::default());

            OS_STATE.with_borrow_mut(|state| {
                state.next_handle = 1;
                state.handles.clear();
                state.next_map = 1;
                state.maps.clear();
            });

            f();

            OS_STATE.with_borrow(|state| {
                assert_eq!(state.handles.len(), 0);
                assert_eq!(state.maps.len(), 0);
            });
        }

        fn open_handle(&mut self) -> HANDLE {
            let handle_value = self.next_handle;
            self.next_handle += 1;
            self.handles.insert(handle_value);
            ptr::without_provenance_mut(handle_value)
        }

        #[track_caller]
        fn close_handle(&mut self, handle: HANDLE) {
            assert!(self.handles.remove(&handle.addr()), "handle already closed");
        }

        fn open_map(&mut self) -> LPVOID {
            let map_value = self.next_map;
            self.next_map += 1;
            self.maps.insert(map_value);
            ptr::without_provenance_mut(map_value * ALLOCATION_GRANULARITY as usize)
        }

        #[track_caller]
        fn close_map(&mut self, map: LPCVOID) {
            assert!(
                self.maps
                    .remove(&(map.addr() / ALLOCATION_GRANULARITY as usize)),
                "map already closed"
            );
        }
    }

    impl Default for Os {
        fn default() -> Self {
            Self::new(Self {
                GetLastError: || 1,
                GetSystemInfo: |sys_info| unsafe {
                    (*sys_info).lpMinimumApplicationAddress =
                        ptr::without_provenance_mut(ALLOCATION_GRANULARITY as usize);
                    (*sys_info).lpMaximumApplicationAddress =
                        ptr::without_provenance_mut(usize::MAX - ALLOCATION_GRANULARITY as usize);
                    (*sys_info).dwAllocationGranularity = ALLOCATION_GRANULARITY;
                },
                GetCurrentProcess: || ptr::without_provenance_mut(usize::MAX),
                GetModuleHandleW: |_| ptr::dangling_mut(),
                GetProcAddress: |_, _| {
                    unsafe extern "system" fn map_view_of_file3(
                        _: HANDLE,
                        _: HANDLE,
                        _: PVOID,
                        _: ULONG64,
                        _: SIZE_T,
                        _: ULONG,
                        _: ULONG,
                        _: *mut MEM_EXTENDED_PARAMETER,
                        _: ULONG,
                    ) -> PVOID {
                        OS_STATE.with_borrow_mut(OsState::open_map)
                    }

                    unsafe { mem::transmute::<MapViewOfFile3, FARPROC>(map_view_of_file3) }
                },
                CreateFileMappingW: |_, _, _, _, _, _| {
                    OS_STATE.with_borrow_mut(OsState::open_handle)
                },
                MapViewOfFile: |_, _, _, _, _| OS_STATE.with_borrow_mut(OsState::open_map),
                UnmapViewOfFile: |map| {
                    OS_STATE.with_borrow_mut(|os| os.close_map(map));
                    1
                },
                CloseHandle: |handle| {
                    OS_STATE.with_borrow_mut(|os| os.close_handle(handle));
                    1
                },
            })
        }
    }
}
