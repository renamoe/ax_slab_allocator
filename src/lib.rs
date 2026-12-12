//! Slab allocator for `no_std` systems. It uses multiple fixed-size slabs with
//! blocks of different sizes (`64` to `4096` bytes) and a
//! [buddy_system_allocator] for slab refills and blocks larger than `4096`
//! bytes.
//!
//! All slabs start empty and lazily allocate `64 * BLK_SIZE` bytes from the
//! backing [`buddy_system_allocator::Heap<32>`] on demand. [`Heap`] provides
//! no internal synchronization and requires `&mut self` for operations.
//!
//! It's based on <https://github.com/weclaw1/slab_allocator>.
//!
//! [buddy_system_allocator]: https://docs.rs/buddy_system_allocator/latest/buddy_system_allocator/

#![no_std]

extern crate alloc;

use alloc::alloc::Layout;
use core::ptr::NonNull;

#[cfg(test)]
mod tests;

mod slab;
use slab::Slab;

/// Number of blocks allocated from the buddy allocator each time a slab grows.
const SET_SIZE: usize = 64;
/// Minimum initial heap size (32 KiB) and granularity required by [`Heap::new`].
const MIN_HEAP_SIZE: usize = 0x8000;

/// Selects which underlying allocator handles a given [`Layout`].
enum HeapAllocator {
    Slab64Bytes,
    Slab128Bytes,
    Slab256Bytes,
    Slab512Bytes,
    Slab1024Bytes,
    Slab2048Bytes,
    Slab4096Bytes,
    BuddyAllocator,
}

/// Error type returned when an allocation fails (for example, out of memory).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct AllocError;

/// A heap allocator backed by seven fixed-block-size slabs (`64`..=`4096`
/// bytes) and a [`buddy_system_allocator::Heap<32>`].
///
/// Requests up to `4096` bytes are served by the smallest slab whose block size
/// accommodates the layout; requests larger than `4096` bytes are forwarded
/// directly to [`buddy_system_allocator::Heap<32>`]. Additional memory regions
/// can be added at runtime via [`Heap::add_memory`].
///
/// `Heap` is not internally synchronized and requires `&mut self` for
/// allocations and deallocations.
pub struct Heap {
    slab_64_bytes: Slab<64>,
    slab_128_bytes: Slab<128>,
    slab_256_bytes: Slab<256>,
    slab_512_bytes: Slab<512>,
    slab_1024_bytes: Slab<1024>,
    slab_2048_bytes: Slab<2048>,
    slab_4096_bytes: Slab<4096>,
    buddy_allocator: buddy_system_allocator::Heap<32>,
}

impl Heap {
    /// Creates a new heap with the given `heap_start_addr` and `heap_size`.
    ///
    /// All slabs start empty and the initial `[heap_start_addr, heap_start_addr + heap_size)`
    /// range is managed by the backing buddy allocator until requested by slabs or
    /// large allocations.
    ///
    /// # Safety
    ///
    /// - `heap_start_addr` must be valid, writable, and unused by anything else
    ///   for the entire `[heap_start_addr, heap_start_addr + heap_size)` range.
    /// - `heap_start_addr + heap_size` must not overflow `usize`.
    /// - The memory region must outlive the returned `Heap` and any active
    ///   allocations obtained from it.
    ///
    /// # Panics
    ///
    /// Panics if `heap_start_addr` is not `4096`-byte aligned, `heap_size < 0x8000`,
    /// or `heap_size` is not a multiple of `0x8000`.
    pub unsafe fn new(heap_start_addr: usize, heap_size: usize) -> Heap {
        assert!(
            heap_start_addr % 4096 == 0,
            "Start address should be page aligned"
        );
        assert!(
            heap_size >= MIN_HEAP_SIZE,
            "Heap size should be greater or equal to minimum heap size"
        );
        assert!(
            heap_size % MIN_HEAP_SIZE == 0,
            "Heap size should be a multiple of minimum heap size"
        );
        Heap {
            slab_64_bytes: Slab::<64>::new(0, 0),
            slab_128_bytes: Slab::<128>::new(0, 0),
            slab_256_bytes: Slab::<256>::new(0, 0),
            slab_512_bytes: Slab::<512>::new(0, 0),
            slab_1024_bytes: Slab::<1024>::new(0, 0),
            slab_2048_bytes: Slab::<2048>::new(0, 0),
            slab_4096_bytes: Slab::<4096>::new(0, 0),
            buddy_allocator: {
                let mut buddy = buddy_system_allocator::Heap::<32>::new();
                buddy.init(heap_start_addr, heap_size);
                buddy
            },
        }
    }

    /// Adds memory to the backing buddy allocator.
    ///
    /// The `[heap_start_addr, heap_start_addr + heap_size)` range may be
    /// non-contiguous with previously registered heap regions.
    ///
    /// # Safety
    ///
    /// - `heap_start_addr` must be valid, writable, unused by anything else,
    ///   and must not overlap with regions already managed by this `Heap`.
    /// - `heap_start_addr + heap_size` must not overflow `usize`.
    /// - The memory region must outlive this `Heap` and any active allocations
    ///   obtained from it.
    ///
    /// # Panics
    ///
    /// Panics if `heap_start_addr` or `heap_size` is not `4096`-byte aligned.
    pub unsafe fn add_memory(&mut self, heap_start_addr: usize, heap_size: usize) {
        assert!(
            heap_start_addr % 4096 == 0,
            "Start address should be page aligned"
        );
        assert!(
            heap_size % 4096 == 0,
            "Add Heap size should be a multiple of page size"
        );
        self.buddy_allocator
            .add_to_heap(heap_start_addr, heap_start_addr + heap_size);
    }

    /// Unused internal helper to grow a specific slab or the buddy allocator
    /// with `[mem_start_addr, mem_start_addr + mem_size)`.
    ///
    /// # Safety
    ///
    /// The caller must ensure `[mem_start_addr, mem_start_addr + mem_size)` is
    /// valid, exclusive, properly aligned for the target allocator, and does
    /// not overlap existing heap memory.
    unsafe fn _grow(&mut self, mem_start_addr: usize, mem_size: usize, slab: HeapAllocator) {
        match slab {
            HeapAllocator::Slab64Bytes => self.slab_64_bytes.grow(mem_start_addr, mem_size),
            HeapAllocator::Slab128Bytes => self.slab_128_bytes.grow(mem_start_addr, mem_size),
            HeapAllocator::Slab256Bytes => self.slab_256_bytes.grow(mem_start_addr, mem_size),
            HeapAllocator::Slab512Bytes => self.slab_512_bytes.grow(mem_start_addr, mem_size),
            HeapAllocator::Slab1024Bytes => self.slab_1024_bytes.grow(mem_start_addr, mem_size),
            HeapAllocator::Slab2048Bytes => self.slab_2048_bytes.grow(mem_start_addr, mem_size),
            HeapAllocator::Slab4096Bytes => self.slab_4096_bytes.grow(mem_start_addr, mem_size),
            HeapAllocator::BuddyAllocator => self
                .buddy_allocator
                .add_to_heap(mem_start_addr, mem_start_addr + mem_size),
        }
    }

    /// Allocates a memory block satisfying `layout`, returning its starting
    /// address on success.
    ///
    /// For `layout.size() <= 4096`, selects the smallest slab whose block size
    /// is at least `max(layout.size(), layout.align())` (capped at `4096` bytes;
    /// note that if `layout.size() <= 4096` and `layout.align() > 4096`, current
    /// routing selects `Slab4096Bytes`, whose chunks are only `4096`-byte aligned).
    /// For `layout.size() > 4096`, delegates to [`buddy_system_allocator::Heap<32>`].
    ///
    /// Time complexity is `O(1)` when the target slab has a free block, and
    /// bounded `O(1)` on slab refill (`SET_SIZE = 64`) or buddy allocation
    /// (constant `ORDER = 32`).
    ///
    /// # Errors
    ///
    /// Returns `Err(AllocError)` if the heap cannot satisfy the request (including
    /// when a slab refill cannot obtain `64 * BLK_SIZE` contiguous bytes from the
    /// buddy allocator).
    pub fn allocate(&mut self, layout: Layout) -> Result<usize, AllocError> {
        match Heap::layout_to_allocator(&layout) {
            HeapAllocator::Slab64Bytes => self
                .slab_64_bytes
                .allocate(layout, &mut self.buddy_allocator),
            HeapAllocator::Slab128Bytes => self
                .slab_128_bytes
                .allocate(layout, &mut self.buddy_allocator),
            HeapAllocator::Slab256Bytes => self
                .slab_256_bytes
                .allocate(layout, &mut self.buddy_allocator),
            HeapAllocator::Slab512Bytes => self
                .slab_512_bytes
                .allocate(layout, &mut self.buddy_allocator),
            HeapAllocator::Slab1024Bytes => self
                .slab_1024_bytes
                .allocate(layout, &mut self.buddy_allocator),
            HeapAllocator::Slab2048Bytes => self
                .slab_2048_bytes
                .allocate(layout, &mut self.buddy_allocator),
            HeapAllocator::Slab4096Bytes => self
                .slab_4096_bytes
                .allocate(layout, &mut self.buddy_allocator),
            HeapAllocator::BuddyAllocator => self
                .buddy_allocator
                .alloc(layout)
                .map(|ptr| ptr.as_ptr() as usize)
                .map_err(|_| AllocError),
        }
    }

    /// Frees a previously allocated block at `ptr`.
    ///
    /// Routes the deallocation strictly according to `layout` via
    /// `Heap::layout_to_allocator`: blocks routed to a slab are pushed back
    /// onto that slab's free list in `O(1)` time (and are not returned to the
    /// buddy allocator), while blocks routed to the buddy allocator are freed
    /// with buddy coalescing (which scans the free list of the corresponding
    /// order, `O(k)` in the number of free blocks of that order).
    ///
    /// # Safety
    ///
    /// - `ptr` must have been returned by a previous call to [`Heap::allocate`]
    ///   on this same `Heap` and must not have already been deallocated.
    /// - `layout` must match the exact `Layout` passed to [`Heap::allocate`];
    ///   passing a different layout routes the pointer to the wrong allocator
    ///   and causes undefined behavior.
    ///
    /// # Panics
    ///
    /// Panics if `ptr == 0` when `layout` routes to the buddy allocator.
    pub unsafe fn deallocate(&mut self, ptr: usize, layout: Layout) {
        match Heap::layout_to_allocator(&layout) {
            HeapAllocator::Slab64Bytes => self.slab_64_bytes.deallocate(ptr),
            HeapAllocator::Slab128Bytes => self.slab_128_bytes.deallocate(ptr),
            HeapAllocator::Slab256Bytes => self.slab_256_bytes.deallocate(ptr),
            HeapAllocator::Slab512Bytes => self.slab_512_bytes.deallocate(ptr),
            HeapAllocator::Slab1024Bytes => self.slab_1024_bytes.deallocate(ptr),
            HeapAllocator::Slab2048Bytes => self.slab_2048_bytes.deallocate(ptr),
            HeapAllocator::Slab4096Bytes => self.slab_4096_bytes.deallocate(ptr),
            HeapAllocator::BuddyAllocator => self
                .buddy_allocator
                .dealloc(NonNull::new(ptr as *mut u8).unwrap(), layout),
        }
    }

    /// Returns bounds `(min, max)` on the usable size of a successful
    /// allocation created with `layout`.
    ///
    /// For slab-routed layouts, returns `(layout.size(), BLK_SIZE)`. For
    /// layouts routed to the buddy allocator (`size > 4096`), currently returns
    /// `(layout.size(), layout.size())` (even though the buddy allocator
    /// internally rounds block sizes up to a power of two).
    pub fn usable_size(&self, layout: Layout) -> (usize, usize) {
        match Heap::layout_to_allocator(&layout) {
            HeapAllocator::Slab64Bytes => (layout.size(), 64),
            HeapAllocator::Slab128Bytes => (layout.size(), 128),
            HeapAllocator::Slab256Bytes => (layout.size(), 256),
            HeapAllocator::Slab512Bytes => (layout.size(), 512),
            HeapAllocator::Slab1024Bytes => (layout.size(), 1024),
            HeapAllocator::Slab2048Bytes => (layout.size(), 2048),
            HeapAllocator::Slab4096Bytes => (layout.size(), 4096),
            HeapAllocator::BuddyAllocator => (layout.size(), layout.size()),
        }
    }

    /// Selects the allocator tier based on `layout.size()` and `layout.align()`.
    fn layout_to_allocator(layout: &Layout) -> HeapAllocator {
        if layout.size() > 4096 {
            HeapAllocator::BuddyAllocator
        } else if layout.size() <= 64 && layout.align() <= 64 {
            HeapAllocator::Slab64Bytes
        } else if layout.size() <= 128 && layout.align() <= 128 {
            HeapAllocator::Slab128Bytes
        } else if layout.size() <= 256 && layout.align() <= 256 {
            HeapAllocator::Slab256Bytes
        } else if layout.size() <= 512 && layout.align() <= 512 {
            HeapAllocator::Slab512Bytes
        } else if layout.size() <= 1024 && layout.align() <= 1024 {
            HeapAllocator::Slab1024Bytes
        } else if layout.size() <= 2048 && layout.align() <= 2048 {
            HeapAllocator::Slab2048Bytes
        } else {
            HeapAllocator::Slab4096Bytes
        }
    }

    /// Returns the sum of all slab block capacities and `buddy_allocator.stats_total_bytes()`.
    ///
    /// Note that because slabs allocate their backing chunks from
    /// `buddy_allocator` (whose `stats_total_bytes()` does not decrease),
    /// memory transferred to slabs is counted twice in this total.
    pub fn total_bytes(&self) -> usize {
        self.slab_64_bytes.total_blocks() * 64
            + self.slab_128_bytes.total_blocks() * 128
            + self.slab_256_bytes.total_blocks() * 256
            + self.slab_512_bytes.total_blocks() * 512
            + self.slab_1024_bytes.total_blocks() * 1024
            + self.slab_2048_bytes.total_blocks() * 2048
            + self.slab_4096_bytes.total_blocks() * 4096
            + self.buddy_allocator.stats_total_bytes()
    }

    /// Returns the sum of allocated slab block bytes and `buddy_allocator.stats_alloc_actual()`.
    ///
    /// Note that `stats_alloc_actual()` already includes the entire `64 * BLK_SIZE`
    /// chunks granted to slabs, so slab allocations are counted twice here.
    pub fn used_bytes(&self) -> usize {
        self.slab_64_bytes.used_blocks() * 64
            + self.slab_128_bytes.used_blocks() * 128
            + self.slab_256_bytes.used_blocks() * 256
            + self.slab_512_bytes.used_blocks() * 512
            + self.slab_1024_bytes.used_blocks() * 1024
            + self.slab_2048_bytes.used_blocks() * 2048
            + self.slab_4096_bytes.used_blocks() * 4096
            + self.buddy_allocator.stats_alloc_actual()
    }

    /// Returns available memory size in bytes (`self.total_bytes() - self.used_bytes()`).
    ///
    /// Because the double-counted slab chunk totals appear in both
    /// [`Heap::total_bytes`] and [`Heap::used_bytes`], they cancel out here,
    /// yielding the actual total free bytes across all slab free lists and the
    /// buddy allocator.
    pub fn available_bytes(&self) -> usize {
        self.total_bytes() - self.used_bytes()
    }
}
