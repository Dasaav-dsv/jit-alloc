#![doc = include_str!("../README.md")]
#![no_std]
#![warn(missing_docs)]

extern crate alloc;

#[cfg(any(test, feature = "std"))]
extern crate std;

use core::{alloc::Layout, num::NonZero, ops};

use alloc::collections::BTreeMap;
use hashbrown::HashMap;
use rustc_hash::FxBuildHasher;
use slab::Slab;

use crate::{
    arch::{
        MemmapSource,
        trap::{TrapCode, trap_rx_rw},
    },
    error::{AllocateError, DeallocateError, LayoutError},
    freelist::Freelist,
    node::Node,
    num::{Unsigned, nonmax::NonMax, positive::Positive},
};

mod arch;
pub mod error;
mod freelist;
mod node;
mod num;
pub mod report;

pub use crate::arch::{clear_cache, protect::JitWriteProtect};

/// Allows using an unsigned integer type with [`JitAlloc`].
///
/// Based on whether a `u8` or `u16` size type is used the allocator overhead may vary.
///
/// The size of a single allocator "shard" (its internal allocation granularity) is
/// `ALIGN << u8::BITS` or `ALIGN << u16::BITS` respectively.
///
/// Note that the minimum allocation granularity still depends on the OS page allocation
/// granularity; using `u8` and `ALIGN=1` nets a shard size of 256 bytes, but if the page
/// size is 4096, only 256/4096 bytes of every allocation are used.
pub trait SizeType: Unsigned {}

impl SizeType for u8 {}

impl SizeType for u16 {}

type Addr = usize;
type AddrBounds = (NonZero<usize>, NonMax<usize>);

type AlignedSize<S> = Positive<S>;
type AlignedOffset<S> = S;

type NodeIndex = NonMax<u32>;
type ShardIndex = NonMax<u32>;

/// An executable memory allocator, the primary type of this crate.
#[derive(Debug)]
pub struct JitAlloc<S: SizeType = u16, const ALIGN: usize = 1> {
    source: MemmapSource,
    addr_bounds: Option<AddrBounds>,

    shards_by_rx: BTreeMap<Addr, ShardIndex>,
    large_shards_by_rx: HashMap<Addr, LargeShard, FxBuildHasher>,

    nodes: AllocList<S, ALIGN>,
}

#[derive(Debug)]
struct AllocList<S: SizeType, const ALIGN: usize> {
    freelist: Freelist<S>,
    shards: Slab<Shard<S>>,
    nodes: Slab<Node<S>>,
}

#[derive(Debug)]
struct Shard<S: SizeType> {
    rx_ptr: *const u8,
    rw_ptr: *mut u8,
    size: usize,
    allocated: HashMap<AlignedOffset<S>, NodeIndex, FxBuildHasher>,
}

#[derive(Debug)]
struct LargeShard {
    rx_ptr: *const u8,
    rw_ptr: *mut u8,
    size: usize,
}

impl<S: SizeType, const ALIGN: usize> JitAlloc<S, ALIGN> {
    /// Allocation granularity used for allocating shards to be subdivided by this allocator.
    pub const SHARD_SIZE: usize = ALIGN << S::BITS;

    /// The upper bound on allocations in shards, larger allocations their own individual shards.
    pub const LARGE_SIZE: usize = Self::SHARD_SIZE / 2;

    /// The minimum alignment supported by this allocator (same as `ALIGN`).
    pub const MIN_ALIGN: usize = {
        assert!(ALIGN.is_power_of_two());
        ALIGN
    };
}

impl<S: SizeType, const ALIGN: usize> JitAlloc<S, ALIGN> {
    /// Returns a new allocator instance.
    ///
    /// Calling this does not allocate any memory.
    ///
    /// # Examples
    ///
    /// ```
    /// use jit_alloc::JitAlloc;
    ///
    /// let alloc = JitAlloc::<u8, 16>::new();
    /// ```
    pub const fn new() -> Self {
        let _ = Self::MIN_ALIGN;
        Self {
            source: MemmapSource::new(),
            addr_bounds: None,
            shards_by_rx: BTreeMap::new(),
            large_shards_by_rx: HashMap::with_hasher(FxBuildHasher),
            nodes: AllocList::new(),
        }
    }

    /// Returns a new allocator instance which will only allocate executable memory
    /// in the provided address range.
    ///
    /// Calling this does not allocate any memory.
    ///
    /// If `addr_bounds` are impossible to satisfy returns `None`.
    ///
    /// # Examples
    ///
    /// ```
    /// use jit_alloc::JitAlloc;
    ///
    /// let alloc = JitAlloc::<u8, 16>::new_in(..=0xffff_ffff).unwrap();
    /// ```
    #[cfg(not(miri))]
    pub fn new_in(addr_bounds: impl ops::RangeBounds<usize>) -> Option<Self> {
        let _ = Self::MIN_ALIGN;
        Self::new_with_source_in(MemmapSource::new(), addr_bounds)
    }

    /// Returns a new allocator that uses a user provided fd to map as executable memory.
    ///
    /// The ownership of the file descriptor is passed to this function. It must be opened
    /// with at least read and write permissions.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::{fs::File, os::fd::IntoRawFd};
    ///
    /// use jit_alloc::JitAlloc;
    ///
    /// let file = File::options()
    ///     .read(true)
    ///     .write(true)
    ///     .create(true)
    ///     .open("example")
    ///     .unwrap();
    ///
    /// let alloc = unsafe {
    ///     JitAlloc::<u16, 1>::new_with_source_fd(file.into_raw_fd()).unwrap()
    /// };
    /// ```
    ///
    /// # Safety
    ///
    /// Other code must not modify the underlying file or use this fd. All memory mapped file
    /// dangers and caveats apply.
    #[cfg(all(unix, not(miri)))]
    pub unsafe fn new_with_source_fd(fd: core::ffi::c_int) -> error::OsResult<Self> {
        let _ = Self::MIN_ALIGN;
        let source = unsafe { MemmapSource::new_with_fd(fd)? };
        Ok(Self {
            source,
            addr_bounds: None,
            shards_by_rx: BTreeMap::new(),
            large_shards_by_rx: HashMap::with_hasher(FxBuildHasher),
            nodes: AllocList::new(),
        })
    }

    /// Returns a new allocator that uses a user provided fd to map as executable memory
    /// only in the provided address range.
    ///
    /// The ownership of the file descriptor is passed to this function. It must be opened
    /// with at least read and write permissions.
    ///
    /// If `addr_bounds` are impossible to satisfy returns `Ok(None)`.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::{fs::File, os::fd::IntoRawFd};
    ///
    /// use jit_alloc::JitAlloc;
    ///
    /// let file = File::options()
    ///     .read(true)
    ///     .write(true)
    ///     .create(true)
    ///     .open("example")
    ///     .unwrap();
    ///
    /// let alloc = unsafe {
    ///     JitAlloc::<u16, 1>::new_with_source_fd(file.into_raw_fd()).unwrap()
    /// };
    /// ```
    ///
    /// # Safety
    ///
    /// Other code must not modify the underlying file or use this fd. All memory mapped file
    /// dangers and caveats apply.
    #[cfg(all(unix, not(miri)))]
    pub unsafe fn new_with_source_fd_in(
        fd: core::ffi::c_int,
        addr_bounds: impl ops::RangeBounds<usize>,
    ) -> error::OsResult<Option<Self>> {
        let _ = Self::MIN_ALIGN;
        let source = unsafe { MemmapSource::new_with_fd(fd)? };
        Ok(Self::new_with_source_in(source, addr_bounds))
    }

    #[cfg(not(miri))]
    fn new_with_source_in(
        source: MemmapSource,
        addr_bounds: impl ops::RangeBounds<usize>,
    ) -> Option<Self> {
        let granularity = source.granularity();
        assert!(granularity.is_power_of_two());

        let start_bound = addr_bounds.start_bound();
        let end_bound = addr_bounds.end_bound();

        if let (ops::Bound::Unbounded, ops::Bound::Unbounded) = (start_bound, end_bound) {
            return Some(Self {
                addr_bounds: None,
                source,
                shards_by_rx: BTreeMap::new(),
                large_shards_by_rx: HashMap::with_hasher(FxBuildHasher),
                nodes: AllocList::new(),
            });
        }

        let min_addr_incl = match start_bound {
            ops::Bound::Included(addr) => Some(*addr),
            ops::Bound::Excluded(addr) => addr.checked_add(1),
            ops::Bound::Unbounded => Some(1),
        };

        let max_addr_excl = match end_bound {
            ops::Bound::Included(addr) => addr.saturating_add(1),
            ops::Bound::Excluded(addr) => *addr,
            ops::Bound::Unbounded => usize::MAX,
        };

        let min_addr = min_addr_incl
            .and_then(|addr| addr.checked_next_multiple_of(granularity))
            .and_then(NonZero::new)?;

        let max_addr = NonMax::new(max_addr_excl & granularity.wrapping_neg())?;

        if max_addr.get() <= min_addr.get()
            || max_addr.get() - min_addr.get() < granularity.max(Self::SHARD_SIZE)
        {
            return None;
        }

        Some(Self {
            addr_bounds: Some((min_addr, max_addr)),
            source,
            shards_by_rx: BTreeMap::new(),
            large_shards_by_rx: HashMap::with_hasher(FxBuildHasher),
            nodes: AllocList::new(),
        })
    }

    /// Allocates memory suitable for this [`Layout`].
    ///
    /// Returns two pointers, one to the read-execute memory mapping, and one to the read-write
    /// memory mapping. The mappings may overlap.
    ///
    /// # Examples
    ///
    /// ```
    /// use core::alloc::Layout;
    ///
    /// use jit_alloc::JitAlloc;
    ///
    /// let mut alloc = JitAlloc::<u8, 16>::new();
    ///
    /// let layout = Layout::new::<[u8; 128]>();
    /// let (rx, rw) = alloc.allocate(layout).unwrap();
    ///
    /// unsafe {
    ///     alloc.deallocate(rx, layout).unwrap();
    /// }
    /// ```
    pub fn allocate(&mut self, layout: Layout) -> Result<(*const u8, *mut u8), AllocateError> {
        if layout.pad_to_align().size() < Self::LARGE_SIZE {
            self.allocate_small(layout)
        } else {
            self.allocate_large(layout)
        }
    }

    fn allocate_small(&mut self, layout: Layout) -> Result<(*const u8, *mut u8), AllocateError> {
        let (layout, size, max_size) = self.pad_layout_small(layout)?;

        let first_fit_index = match self.nodes.freelist.first_fit(max_size) {
            Some((_, node_index)) => node_index,
            None => self.allocate_shard()?,
        };

        let shard_index = *self.nodes[first_fit_index].unwrap_free().shard_index;

        let (size, offset) =
            self.nodes
                .allocate_in_node(shard_index, first_fit_index, size, layout.align())?;

        let shard = self.nodes.shard(shard_index);

        let size_bytes = size.as_wide().as_usize() * ALIGN;
        assert!(size_bytes >= layout.size(), "size too small");

        let offset_bytes = offset.as_usize() * ALIGN;

        let rx_ptr = shard.rx_ptr.wrapping_add(offset_bytes);
        assert_eq!(rx_ptr.align_offset(layout.align()), 0, "alignment failed");

        let rw_ptr = shard.rw_ptr.wrapping_add(offset_bytes);
        assert_eq!(rw_ptr.align_offset(layout.align()), 0, "alignment failed");

        Ok((rx_ptr, rw_ptr))
    }

    fn allocate_large(&mut self, layout: Layout) -> Result<(*const u8, *mut u8), AllocateError> {
        let layout = self.pad_layout_large(layout)?;

        let size = layout.size();
        let (rx_ptr, rw_ptr) = self.map_rx_rw(size)?;

        self.large_shards_by_rx.insert(
            rx_ptr.addr(),
            LargeShard {
                rx_ptr,
                rw_ptr,
                size,
            },
        );

        Ok((rx_ptr, rw_ptr))
    }

    fn allocate_shard(&mut self) -> Result<NodeIndex, AllocateError> {
        let size = self.shard_size();
        let (rx_ptr, rw_ptr) = self.map_rx_rw(size)?;

        let shard_index = self
            .nodes
            .shards
            .insert(Shard {
                rx_ptr,
                rw_ptr,
                allocated: HashMap::with_hasher(FxBuildHasher),
                size,
            })
            .try_into()
            .expect("too many shards");

        let node_index = match self.nodes.allocate_in_shard(
            shard_index,
            AlignedSize::MAX,
            AlignedOffset::ZERO,
            None,
            None,
        ) {
            Ok(index) => index,
            Err(e) => unsafe {
                let _ = self.source.unmap_rx_rw(rx_ptr, rw_ptr, size);
                return Err(e);
            },
        };

        self.shards_by_rx.insert(rx_ptr.addr(), shard_index);

        Ok(node_index)
    }

    /// Deallocates memory previously allocated by a call to [`allocate`](JitAlloc::allocate).
    ///
    /// This allocator is hardened against double frees and won't cause immediate UB, however
    /// other code using the allocated memory is likely to make assumptions that make this
    /// function `unsafe`.
    ///
    /// # Examples
    ///
    /// ```
    /// use core::alloc::Layout;
    ///
    /// use jit_alloc::JitAlloc;
    ///
    /// let mut alloc = JitAlloc::<u8, 16>::new();
    ///
    /// let layout = Layout::new::<[u8; 128]>();
    /// let (rx, rw) = alloc.allocate(layout).unwrap();
    ///
    /// unsafe {
    ///     alloc.deallocate(rx, layout).unwrap();
    /// }
    /// ```
    ///
    /// # Safety
    ///
    /// - `rx_ptr` must be the same as returned [`allocate`](JitAlloc::allocate) previously.
    /// - `layout` must be the same as passed to [`allocate`](JitAlloc::allocate) previously.
    /// - Each call to `deallocate` must correspond to at most one [`allocate`](JitAlloc::allocate).
    pub unsafe fn deallocate(
        &mut self,
        rx_ptr: *const u8,
        layout: Layout,
    ) -> Result<(), DeallocateError> {
        if rx_ptr.align_offset(ALIGN) != 0 {
            return Err(DeallocateError::InvalidParameter);
        }

        if layout.pad_to_align().size() < Self::LARGE_SIZE {
            self.deallocate_small(rx_ptr, layout)
        } else {
            self.deallocate_large(rx_ptr, layout)
        }
    }

    /// Returns the OS page allocation granularity respected by this allocator.
    ///
    /// It is not possible to allocate memory with alignment greater than this value.
    ///
    /// # Examples
    ///
    /// ```
    /// use jit_alloc::JitAlloc;
    ///
    /// let alloc = JitAlloc::<u16, 1>::new();
    /// let page_granularity = alloc.page_granularity();
    /// assert!(page_granularity.is_power_of_two())
    /// ```
    pub fn page_granularity(&self) -> usize {
        self.source.granularity()
    }

    fn deallocate_small(
        &mut self,
        rx_ptr: *const u8,
        layout: Layout,
    ) -> Result<(), DeallocateError> {
        let (_, size, _) = self.pad_layout_small(layout)?;

        let rx_addr = rx_ptr.addr();

        let (&shard_addr, &shard_index) = self
            .shards_by_rx
            .range(..=rx_addr)
            .next_back()
            .ok_or(DeallocateError::InvalidParameter)?;

        let offset = AlignedOffset::<S>::try_from((rx_addr - shard_addr) / ALIGN)
            .map_err(|_| DeallocateError::InvalidParameter)?;

        let node_index = *self
            .nodes
            .shard(shard_index)
            .allocated
            .get(&offset)
            .ok_or(DeallocateError::InvalidParameter)?;

        let node = self.nodes[node_index].unwrap_allocated();

        if *node.allocated_offset != offset || *node.allocated_size != size {
            return Err(DeallocateError::DoubleFree);
        }

        if let Some(last_index) = self.nodes.deallocate_in_shard(shard_index, node_index)? {
            self.nodes.nodes.remove(last_index.get() as usize);

            let Shard { rx_ptr, rw_ptr, .. } = *self.nodes.shard(shard_index);
            self.shards_by_rx.remove(&shard_addr);

            unsafe {
                let size = self.shard_size();
                self.source.unmap_rx_rw(rx_ptr, rw_ptr, size)?;
            }
        } else {
            let size_bytes = size.as_wide().as_usize() * ALIGN;
            let offset_bytes = offset.as_usize() * ALIGN;

            let rw_ptr = self
                .nodes
                .shard(shard_index)
                .rw_ptr
                .wrapping_add(offset_bytes);

            unsafe {
                trap_rx_rw(rx_ptr, rw_ptr, size_bytes);
            }
        }

        Ok(())
    }

    fn deallocate_large(
        &mut self,
        rx_ptr: *const u8,
        layout: Layout,
    ) -> Result<(), DeallocateError> {
        let layout = self.pad_layout_large(layout)?;

        let shard = self
            .large_shards_by_rx
            .get(&rx_ptr.addr())
            .ok_or(DeallocateError::InvalidParameter)?;

        if shard.size != layout.size() {
            return Err(DeallocateError::InvalidParameter);
        }

        let shard = self.large_shards_by_rx.remove(&rx_ptr.addr()).unwrap();

        unsafe {
            self.source
                .unmap_rx_rw(shard.rx_ptr, shard.rw_ptr, shard.size)?;
        }

        Ok(())
    }

    fn map_rx_rw(&mut self, size: usize) -> Result<(*const u8, *mut u8), AllocateError> {
        let (rx_ptr, rw_ptr) = match self.addr_bounds {
            None => self.source.map_rx_rw(size)?,
            #[cfg(miri)]
            _ => unreachable!(),
            #[cfg(not(miri))]
            Some(bounds) => self.source.map_rx_rw_in(size, bounds)?,
        };

        unsafe {
            trap_rx_rw(rx_ptr, rw_ptr, size);
        }

        Ok((rx_ptr, rw_ptr))
    }

    fn pad_layout_small(
        &self,
        layout: Layout,
    ) -> Result<(Layout, AlignedSize<S>, AlignedSize<S>), LayoutError> {
        let granularity = self.page_granularity();
        let (layout, max_size) = pad_layout_to(layout, ALIGN, granularity)?;

        let Ok(size) = AlignedSize::<S>::try_from(layout.size().div_ceil(ALIGN)) else {
            return Err(LayoutError::Size(layout.size()));
        };

        let Ok(max_size) = AlignedSize::<S>::try_from(max_size.div_ceil(ALIGN)) else {
            return Err(LayoutError::Size(layout.size()));
        };

        Ok((layout, size, max_size))
    }

    fn pad_layout_large(&self, layout: Layout) -> Result<Layout, LayoutError> {
        let granularity = self.page_granularity();
        Ok(pad_layout_to(layout, granularity, granularity)?
            .0
            .pad_to_align())
    }

    fn shard_size(&self) -> usize {
        self.page_granularity().max(Self::SHARD_SIZE)
    }
}

fn pad_layout_to(
    layout: Layout,
    min_align: usize,
    max_align: usize,
) -> Result<(Layout, usize), LayoutError> {
    let layout = layout
        .extend(Layout::new::<TrapCode>())?
        .0
        .align_to(min_align)?;

    if layout.align() > max_align {
        return Err(LayoutError::Overaligned {
            align: layout.align(),
            max_align,
        });
    }

    if layout.align() <= min_align {
        return Ok((layout, layout.size()));
    }

    let overhead = Layout::from_size_align(layout.align() - min_align, min_align)?;
    let overhead_layout = layout.extend(overhead)?.0.pad_to_align();

    Ok((layout, overhead_layout.size()))
}

impl<S: SizeType, const ALIGN: usize> Default for JitAlloc<S, ALIGN> {
    fn default() -> Self {
        const { Self::new() }
    }
}

impl<S: SizeType, const ALIGN: usize> Drop for JitAlloc<S, ALIGN> {
    fn drop(&mut self) {
        unsafe {
            for shard in self.nodes.shards.drain() {
                let _ = self
                    .source
                    .unmap_rx_rw(shard.rx_ptr, shard.rw_ptr, shard.size);
            }

            for (_, shard) in self.large_shards_by_rx.drain() {
                let _ = self
                    .source
                    .unmap_rx_rw(shard.rx_ptr, shard.rw_ptr, shard.size);
            }
        }
    }
}

impl<S: SizeType, const ALIGN: usize> AllocList<S, ALIGN> {
    const fn new() -> Self {
        Self {
            freelist: Freelist::new(),
            shards: Slab::new(),
            nodes: Slab::new(),
        }
    }

    fn allocate_in_node(
        &mut self,
        shard_index: ShardIndex,
        node_index: NodeIndex,
        size: AlignedSize<S>,
        align: usize,
    ) -> Result<(AlignedSize<S>, AlignedOffset<S>), AllocateError> {
        let mut node = self[node_index].clone();

        let mut original = (node.size(), node_index);

        let shard = self.shard(shard_index);

        let offset_bytes = node.offset().as_usize() * ALIGN;

        let rx_ptr_base = shard.rx_ptr.wrapping_add(offset_bytes);
        let rx_align_offset = rx_ptr_base.align_offset(align);

        let rw_ptr_base = shard.rw_ptr.wrapping_add(offset_bytes);
        let rw_align_offset = rw_ptr_base.align_offset(align);

        assert_eq!(rx_align_offset, rw_align_offset, "impossible alignment",);

        let align_offset: AlignedOffset<S> = rx_align_offset
            .div_ceil(ALIGN)
            .try_into()
            .expect("alignment must fit shard");

        if let Some(prev_size) = AlignedSize::<S>::new(align_offset.as_wide()) {
            let new_offset = node
                .offset()
                .checked_add(align_offset)
                .expect("offset must fit shard");

            self.adjust_node(
                node_index,
                -prev_size.as_wide().as_signed(),
                Some(new_offset),
            );

            self.allocate_in_shard(
                shard_index,
                prev_size,
                node.offset(),
                Some(node_index),
                node.prev(),
            )?;

            node = self[node_index].clone();
            original = (node.size(), node_index);
        }

        assert!(node.size() >= size, "node is too small");

        if let Some(next_size) = node.size().checked_sub(size) {
            let next_offset = (size + node.offset()).get().expect("offset must fit shard");

            if let Some(next_index) = node.next() {
                assert!(
                    self[next_index].offset() > next_offset,
                    "next offset contradiction",
                );

                self.adjust_node(
                    next_index,
                    next_size.as_wide().as_signed(),
                    Some(next_offset),
                );
            } else {
                self.allocate_in_shard(
                    shard_index,
                    next_size,
                    next_offset,
                    node.next(),
                    Some(node_index),
                )?;
            }
        }

        self.remove_from_freelist(original);

        self.shard_mut(shard_index)
            .allocated
            .try_insert(node.offset(), node_index)
            .expect("can't overwrite another node");

        let node = self[node_index].make_allocated(size, node.offset());
        *node.size = size;

        Ok((size, *node.offset))
    }

    fn allocate_in_shard(
        &mut self,
        shard_index: ShardIndex,
        size: AlignedSize<S>,
        offset: AlignedOffset<S>,
        next: Option<NodeIndex>,
        prev: Option<NodeIndex>,
    ) -> Result<NodeIndex, AllocateError> {
        let key = self.nodes.insert(Node::Free {
            shard_index,
            next_free: None,
            prev_free: None,
            next,
            prev,
            size,
            offset,
        });

        let node_index = match NodeIndex::try_from(key) {
            Ok(index) => index,
            Err(_) => {
                self.nodes.remove(key);
                return Err(AllocateError::Capacity);
            }
        };

        if let Some(next_index) = next {
            *self[next_index].prev_mut() = Some(node_index);
        } else if let Some(prev_index) = prev {
            assert_eq!(self[prev_index].next(), None, "broken link");
        }

        if let Some(prev_index) = prev {
            *self[prev_index].next_mut() = Some(node_index);
        } else if let Some(next_index) = next {
            assert_eq!(self[next_index].prev(), None, "broken link");
        }

        self.insert_into_freelist((size, node_index));

        Ok(node_index)
    }

    fn deallocate_in_shard(
        &mut self,
        shard_index: ShardIndex,
        node_index: NodeIndex,
    ) -> Result<Option<NodeIndex>, DeallocateError> {
        let node = self[node_index].unwrap_allocated();
        let allocated_offset = *node.allocated_offset;

        if let Some(merge_size) = node.size.checked_sub(AlignedSize::MIN) {
            let merge_offset = node
                .offset
                .checked_add(S::ONE)
                .expect("offset must fit shard");

            if let Some(next_index) = *node.next {
                self.adjust_node(
                    next_index,
                    merge_size.as_wide().as_signed(),
                    Some(merge_offset),
                );
            } else {
                self.allocate_in_shard(
                    shard_index,
                    merge_size,
                    merge_offset,
                    None,
                    Some(node_index),
                )
                .map_err(|_| DeallocateError::Other)?;
            }
        }

        self.shard_mut(shard_index)
            .allocated
            .remove(&allocated_offset);

        let node = self[node_index].make_free(None, None, shard_index);
        *node.size = AlignedSize::MIN;

        if let Some(prev_index) = *node.prev {
            if let Some(next_index) = *node.next {
                let (prev, next) = self.get2_mut(prev_index, next_index);

                *prev.next_mut() = Some(next_index);
                *next.prev_mut() = Some(prev_index);
            } else {
                let prev = &mut self[prev_index];
                *prev.next_mut() = None;
            }

            self.nodes.remove(node_index.get() as usize);

            self.adjust_node(prev_index, S::Wide::ONE.as_signed(), None);

            Ok(None)
        } else if { node.next }.is_some() {
            let node = &mut self[node_index];

            let node = (node.size(), node_index);
            self.insert_into_freelist(node);

            Ok(None)
        } else {
            // `prev` and `next` are None, this is the last node.
            assert!(self.shard(shard_index).allocated.is_empty(), "broken link");
            Ok(Some(node_index))
        }
    }

    fn adjust_node(
        &mut self,
        node_index: NodeIndex,
        delta_size: <S::Wide as Unsigned>::Signed,
        new_offset: Option<AlignedOffset<S>>,
    ) {
        let node = &mut self[node_index];

        let old_size = node.size();
        let new_size = node
            .size()
            .as_wide()
            .checked_add_signed(delta_size)
            .and_then(AlignedSize::new)
            .expect("size must fit node");

        *node.size_mut() = new_size;

        if let Some(new_offset) = new_offset {
            *node.offset_mut() = new_offset;
        }

        if let Node::Free { .. } = self[node_index] {
            self.adjust_in_freelist((old_size, node_index), new_size);
        }
    }

    fn insert_into_freelist(&mut self, (size, node_index): (AlignedSize<S>, NodeIndex)) {
        let _free = self[node_index].unwrap_free();

        if let Err((_, next_index)) = self.freelist.try_insert((size, node_index)) {
            self.link_free_node(node_index, next_index);
        }
    }

    fn remove_from_freelist(&mut self, (size, node_index): (AlignedSize<S>, NodeIndex)) {
        let prev_free = *self[node_index].unwrap_free().prev_free;

        if let Some(prev_free) = prev_free {
            self.freelist.replace((size, node_index), prev_free);
        } else {
            self.freelist.remove((size, node_index));
        }

        self.unlink_free_node(node_index);
    }

    fn adjust_in_freelist(
        &mut self,
        (size, node_index): (AlignedSize<S>, NodeIndex),
        new_size: AlignedSize<S>,
    ) {
        if size == new_size {
            return;
        }

        let prev_free = *self[node_index].unwrap_free().prev_free;

        self.unlink_free_node(node_index);

        let maybe_next_index = if let Some(prev_free) = prev_free {
            self.freelist
                .adjust_replace((size, node_index), new_size, prev_free)
        } else {
            self.freelist.adjust_remove((size, node_index), new_size)
        };

        if let Err((_, next_index)) = maybe_next_index {
            self.link_free_node(node_index, next_index);
        }
    }

    fn link_free_node(&mut self, node_index: NodeIndex, next_index: NodeIndex) {
        let (node, next) = self.get2_mut(node_index, next_index);
        let node = node.unwrap_free();
        let next = next.unwrap_free();

        let next_next_index = *next.next_free;
        let next_prev_index = *next.prev_free;

        *node.next_free = Some(next_index);
        *node.prev_free = Some(next_prev_index.unwrap_or(next_index));

        *next.next_free = Some(next_next_index.unwrap_or(node_index));
        *next.prev_free = Some(node_index);

        if let Some(next_prev_index) = next_prev_index {
            *self[next_prev_index].unwrap_free().next_free = Some(node_index);
        }
    }

    fn unlink_free_node(&mut self, node_index: NodeIndex) {
        let node = self[node_index].unwrap_free();

        let next_free = *node.next_free;
        let prev_free = *node.prev_free;

        *node.next_free = None;
        *node.prev_free = None;

        if let Some(next_index) = next_free
            && let Some(prev_index) = prev_free
        {
            if next_index == prev_index {
                let prev = self[prev_index].unwrap_free();
                *prev.next_free = None;
                *prev.prev_free = None;
            } else {
                let (next, prev) = self.get2_mut(next_index, prev_index);
                let next = next.unwrap_free();
                let prev = prev.unwrap_free();

                *next.prev_free = Some(prev_index);
                *prev.next_free = Some(next_index);

                assert_ne!(*next.next_free, Some(node_index), "broken link");
                assert_ne!(*prev.prev_free, Some(node_index), "broken link");
            }
        } else {
            assert!(
                next_free.is_none() && prev_free.is_none(),
                "broken list links",
            );
        }
    }

    fn get2_mut(&mut self, node1: NodeIndex, node2: NodeIndex) -> (&mut Node<S>, &mut Node<S>) {
        self.nodes
            .get2_mut(node1.get() as usize, node2.get() as usize)
            .expect("Slab indices are unique and don't dangle")
    }

    fn shard(&self, shard_index: ShardIndex) -> &Shard<S> {
        &self.shards[shard_index.get() as usize]
    }

    fn shard_mut(&mut self, shard_index: ShardIndex) -> &mut Shard<S> {
        &mut self.shards[shard_index.get() as usize]
    }
}

impl<S: SizeType, const ALIGN: usize> ops::Index<NodeIndex> for AllocList<S, ALIGN> {
    type Output = Node<S>;

    fn index(&self, index: NodeIndex) -> &Self::Output {
        &self.nodes[index.get() as usize]
    }
}

impl<S: SizeType, const ALIGN: usize> ops::IndexMut<NodeIndex> for AllocList<S, ALIGN> {
    fn index_mut(&mut self, index: NodeIndex) -> &mut Self::Output {
        &mut self.nodes[index.get() as usize]
    }
}

unsafe impl<S: SizeType> Send for Shard<S> {}
unsafe impl<S: SizeType> Sync for Shard<S> {}

unsafe impl Send for LargeShard {}
unsafe impl Sync for LargeShard {}

#[cfg(test)]
mod tests {
    use core::slice;

    use alloc::{alloc::Layout, vec};

    use rand::{RngExt, distr::uniform::SampleRange};

    use crate::{JitAlloc, SizeType};

    #[test]
    fn test_u8_16() {
        test_alloc_class(JitAlloc::<u8, 16>::new(), 1..=1920);
    }

    #[test]
    fn test_u8_32() {
        test_alloc_class(JitAlloc::<u8, 32>::new(), 1..=3840);
    }

    #[test]
    fn test_u8_64() {
        test_alloc_class(JitAlloc::<u8, 64>::new(), 1..=7680);
    }

    #[test]
    fn test_u8_128() {
        test_alloc_class(JitAlloc::<u8, 128>::new(), 1..=15360);
    }

    #[test]
    fn test_u16_1_small() {
        test_alloc_class(JitAlloc::<u16, 1>::new(), 1..=120);
    }

    #[test]
    fn test_u16_1_large() {
        test_alloc_class(JitAlloc::<u16, 1>::new(), 1..=32704);
    }

    #[test]
    fn test_u16_2_small() {
        test_alloc_class(JitAlloc::<u16, 2>::new(), 1..=240);
    }

    #[test]
    fn test_u16_2_large() {
        test_alloc_class(JitAlloc::<u16, 2>::new(), 1..=65408);
    }

    #[test]
    fn test_u16_4_small() {
        test_alloc_class(JitAlloc::<u16, 4>::new(), 1..=480);
    }

    #[test]
    fn test_u16_4_large() {
        test_alloc_class(JitAlloc::<u16, 4>::new(), 1..=130816);
    }

    #[test]
    fn test_u16_8_small() {
        test_alloc_class(JitAlloc::<u16, 8>::new(), 1..=960);
    }

    #[test]
    fn test_u16_8_large() {
        test_alloc_class(JitAlloc::<u16, 8>::new(), 1..=261632);
    }

    #[test]
    fn test_u16_16_small() {
        test_alloc_class(JitAlloc::<u16, 16>::new(), 1..=1920);
    }

    #[test]
    fn test_u16_16_large() {
        test_alloc_class(JitAlloc::<u16, 16>::new(), 1..=523264);
    }

    #[cfg(all(
        not(miri),
        any(
            windows,
            target_os = "linux",
            target_os = "freebsd",
            target_os = "netbsd",
        ),
        target_pointer_width = "64",
    ))]
    mod tests_4gb {
        use super::*;

        #[test]
        fn test_u8_16() {
            let alloc = JitAlloc::<u8, 16>::new_in(..=0xffffffff).unwrap();
            test_alloc_class(alloc, 1..=1920);
        }

        #[test]
        fn test_u8_128() {
            let alloc = JitAlloc::<u8, 128>::new_in(..=0xffffffff).unwrap();
            test_alloc_class(alloc, 1..=15360);
        }

        #[test]
        fn test_u16_1_small() {
            let alloc = JitAlloc::<u16, 1>::new_in(..=0xffffffff).unwrap();
            test_alloc_class(alloc, 1..=120);
        }

        #[test]
        fn test_u16_1_large() {
            let alloc = JitAlloc::<u16, 1>::new_in(..=0xffffffff).unwrap();
            test_alloc_class(alloc, 1..=32704);
        }

        #[test]
        fn test_u16_16_small() {
            let alloc = JitAlloc::<u16, 16>::new_in(..=0xffffffff).unwrap();
            test_alloc_class(alloc, 1..=1920);
        }

        #[test]
        fn test_u16_16_large() {
            let alloc = JitAlloc::<u16, 16>::new_in(..=0xffffffff).unwrap();
            test_alloc_class(alloc, 1..=523264);
        }
    }

    fn test_alloc_class<S: SizeType, const ALIGN: usize>(
        mut alloc: JitAlloc<S, ALIGN>,
        size: impl SampleRange<usize> + Clone,
    ) {
        let mut rng = rand::rng();

        let mut allocs = vec![];
        #[cfg(miri)]
        allocs.resize_with(50, || None);
        #[cfg(not(miri))]
        allocs.resize_with(1000, || None);

        #[cfg(miri)]
        let count = 0..1000;
        #[cfg(not(miri))]
        let count = 0..1000000;

        for _ in count {
            let i = rng.random_range(0..allocs.len());

            match allocs[i].take() {
                None => {
                    let size = rng.random_range(size.clone());
                    let align = 1 << rng.random_range(0..8);
                    let layout = Layout::from_size_align(size, align).unwrap();

                    let (rx, rw) = alloc.allocate(layout).unwrap();

                    let rw = unsafe { slice::from_raw_parts_mut(rw, size) };

                    if let Some((low, high)) = alloc.addr_bounds {
                        assert!(rx.addr() >= low.get());
                        assert!(rx.addr() <= high.get() - layout.size());
                    }

                    allocs[i] = Some((rx, rw, layout));
                }
                Some((rx_ptr, _, layout)) => unsafe {
                    alloc.deallocate(rx_ptr, layout).unwrap();
                },
            }
        }
    }

    #[test]
    #[cfg(all(unix, not(miri)))]
    fn source_fd_test() {
        use std::{
            env,
            fs::{self, File},
            os::fd::IntoRawFd,
            path::PathBuf,
        };

        let mut path = PathBuf::from(env::args_os().next().unwrap());
        path.set_file_name("source_fd_test");

        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)
            .unwrap();

        fs::remove_file(path).unwrap();

        let alloc = unsafe { JitAlloc::<u16, 1>::new_with_source_fd(file.into_raw_fd()).unwrap() };

        test_alloc_class(alloc, 1..=32704);
    }
}
