//! Fixed-block-size slab backed by an intrusive singly-linked free list.

use alloc::alloc::Layout;

use super::AllocError;

/// A slab managing fixed-size blocks of `BLK_SIZE` bytes, refilling up to
/// `REFILL_BLOCKS` blocks at a time from the backing buddy allocator.
///
/// `BLK_SIZE` must be at least `size_of::<usize>()` (to store an intrusive
/// [`FreeBlock`] pointer) and a power of two at most `4096`. `REFILL_BLOCKS`
/// must be a nonzero power of two such that `REFILL_BLOCKS * BLK_SIZE` does
/// not overflow `usize`. When refilling, chunks are requested with alignment
/// `chunk_size.min(4096)`, which is always at least `BLK_SIZE` for every
/// fallback size down to a single block.
pub struct Slab<const BLK_SIZE: usize, const REFILL_BLOCKS: usize> {
    free_block_list: FreeBlockList<BLK_SIZE>,
}

impl<const BLK_SIZE: usize, const REFILL_BLOCKS: usize> Slab<BLK_SIZE, REFILL_BLOCKS> {
    /// Creates a new [`Slab`] over the `[start_addr, start_addr + slab_size)`
    /// region, dividing it into `slab_size / BLK_SIZE` blocks.
    ///
    /// Passing `(0, 0)` creates an empty slab with zero blocks without
    /// dereferencing `start_addr`.
    ///
    /// # Safety
    ///
    /// If `slab_size >= BLK_SIZE`, `[start_addr, start_addr + slab_size)` must
    /// be valid, writable, unused memory aligned suitably for [`FreeBlock`] and
    /// `BLK_SIZE`, and must outlive the slab.
    pub unsafe fn new(start_addr: usize, slab_size: usize) -> Slab<BLK_SIZE, REFILL_BLOCKS> {
        const {
            assert!(BLK_SIZE >= core::mem::size_of::<FreeBlock>());
            assert!(BLK_SIZE.is_power_of_two());
            assert!(BLK_SIZE <= 4096);
            assert!(REFILL_BLOCKS >= 1);
            assert!(REFILL_BLOCKS.is_power_of_two());
            assert!(REFILL_BLOCKS.checked_mul(BLK_SIZE).is_some());
        }
        let num_of_blocks = slab_size / BLK_SIZE;
        Slab {
            free_block_list: FreeBlockList::new(start_addr, BLK_SIZE, num_of_blocks),
        }
    }

    /// Returns the number of free blocks currently cached in this slab.
    pub fn free_blocks(&self) -> usize {
        self.free_block_list.len()
    }

    /// Splits `[start_addr, start_addr + slab_size)` into `slab_size / BLK_SIZE`
    /// blocks and pushes them onto the slab's free list in ascending order so
    /// the highest-addressed block ends up at the head.
    ///
    /// # Safety
    ///
    /// `[start_addr, start_addr + slab_size)` must be valid, writable, unused
    /// memory aligned for [`FreeBlock`] and outliving this slab.
    pub unsafe fn grow(&mut self, start_addr: usize, slab_size: usize) {
        let num_of_blocks = slab_size / BLK_SIZE;
        for i in 0..num_of_blocks {
            let new_block = (start_addr + i * BLK_SIZE) as *mut FreeBlock;
            self.free_block_list.push(&mut *new_block);
        }
    }

    /// Allocates a single block of `BLK_SIZE` bytes from this slab.
    ///
    /// If the free list is empty, requests `REFILL_BLOCKS * BLK_SIZE` bytes
    /// from `buddy` with alignment `(blocks * BLK_SIZE).min(4096)`. If that
    /// fails, automatically halves the requested block count down to `1` block
    /// (`BLK_SIZE`) before returning [`AllocError`].
    pub fn allocate(
        &mut self,
        _layout: Layout,
        buddy: &mut buddy_system_allocator::Heap<32>,
    ) -> Result<usize, AllocError> {
        match self.free_block_list.pop() {
            Some(block) => Ok(block.addr()),
            None => self.refill(buddy),
        }
    }

    /// Cold slow path that refills this slab from `buddy`, halving the batch
    /// size from `REFILL_BLOCKS` down to `1` block on allocation failure.
    #[cold]
    #[inline(never)]
    fn refill(
        &mut self,
        buddy: &mut buddy_system_allocator::Heap<32>,
    ) -> Result<usize, AllocError> {
        const {
            assert!(BLK_SIZE >= core::mem::size_of::<FreeBlock>());
            assert!(BLK_SIZE.is_power_of_two());
            assert!(BLK_SIZE <= 4096);
            assert!(REFILL_BLOCKS >= 1);
            assert!(REFILL_BLOCKS.is_power_of_two());
            assert!(REFILL_BLOCKS.checked_mul(BLK_SIZE).is_some());
        }
        let mut blocks = REFILL_BLOCKS;
        while blocks >= 1 {
            let chunk_size = blocks * BLK_SIZE;
            // Keep page alignment for >= 4 KiB chunks, and drop alignment to
            // `chunk_size` (which is a power of two >= BLK_SIZE) when falling
            // back below 4 KiB so buddy does not round the allocation back up
            // to 4096 bytes.
            let align = chunk_size.min(4096);
            // SAFETY: `BLK_SIZE` (<= 4096) and `blocks` are nonzero powers of
            // two whose product does not overflow, so `chunk_size` and `align`
            // are valid nonzero powers of two with `BLK_SIZE <= align <= chunk_size`.
            let layout = unsafe { Layout::from_size_align_unchecked(chunk_size, align) };
            if let Ok(ptr) = buddy.alloc(layout) {
                let addr = ptr.as_ptr() as usize;
                if blocks == 1 {
                    return Ok(addr);
                }
                unsafe {
                    self.grow(addr, chunk_size);
                }
                return Ok(self.free_block_list.pop().unwrap().addr());
            }
            blocks >>= 1;
        }
        Err(AllocError)
    }

    /// Returns a block at `ptr` back to this slab's free list.
    ///
    /// Blocks are retained by the slab and never returned to the buddy allocator.
    pub fn deallocate(&mut self, ptr: usize) {
        let ptr = ptr as *mut FreeBlock;
        unsafe {
            self.free_block_list.push(&mut *ptr);
        }
    }
}

/// Intrusive singly-linked LIFO list of free blocks of size `BLK_SIZE`.
struct FreeBlockList<const BLK_SIZE: usize> {
    len: usize,
    head: Option<&'static mut FreeBlock>,
}

impl<const BLK_SIZE: usize> FreeBlockList<BLK_SIZE> {
    /// Builds a free list over `num_of_blocks` contiguous blocks starting at
    /// `start_addr`, placing block `0` at the head.
    unsafe fn new(
        start_addr: usize,
        block_size: usize,
        num_of_blocks: usize,
    ) -> FreeBlockList<BLK_SIZE> {
        let mut new_list = FreeBlockList::new_empty();
        for i in (0..num_of_blocks).rev() {
            let new_block = (start_addr + i * block_size) as *mut FreeBlock;
            new_list.push(&mut *new_block);
        }
        new_list
    }

    /// Creates an empty free list.
    fn new_empty() -> FreeBlockList<BLK_SIZE> {
        FreeBlockList { len: 0, head: None }
    }

    /// Returns the number of free blocks currently in the list.
    fn len(&self) -> usize {
        self.len
    }

    /// Pops the head block from the free list.
    fn pop(&mut self) -> Option<&'static mut FreeBlock> {
        self.head.take().map(|node| {
            self.head = node.next.take();
            self.len -= 1;
            node
        })
    }

    /// Pushes `free_block` onto the head of the free list.
    fn push(&mut self, free_block: &'static mut FreeBlock) {
        free_block.next = self.head.take();
        self.len += 1;
        self.head = Some(free_block);
    }

    /// Returns `true` if the free list contains no blocks.
    #[allow(dead_code)]
    fn is_empty(&self) -> bool {
        self.head.is_none()
    }
}

/// Intrusive free-list node stored in place at the start of an unallocated block.
struct FreeBlock {
    next: Option<&'static mut FreeBlock>,
}

impl FreeBlock {
    /// Returns the starting address of this block.
    fn addr(&self) -> usize {
        self as *const _ as usize
    }
}
