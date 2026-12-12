//! Fixed-block-size slab backed by an intrusive singly-linked free list.

use alloc::alloc::Layout;

use super::{AllocError, SET_SIZE};

/// A slab managing fixed-size blocks of `BLK_SIZE` bytes.
///
/// `BLK_SIZE` must be at least `size_of::<usize>()` (to store an intrusive
/// [`FreeBlock`] pointer) and a power of two at most `4096` so that `4096`-byte
/// aligned chunks from the buddy allocator yield `BLK_SIZE`-aligned blocks.
pub struct Slab<const BLK_SIZE: usize> {
    free_block_list: FreeBlockList<BLK_SIZE>,
    total_blocks: usize,
}

impl<const BLK_SIZE: usize> Slab<BLK_SIZE> {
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
    pub unsafe fn new(start_addr: usize, slab_size: usize) -> Slab<BLK_SIZE> {
        let num_of_blocks = slab_size / BLK_SIZE;
        Slab {
            free_block_list: FreeBlockList::new(start_addr, BLK_SIZE, num_of_blocks),
            total_blocks: num_of_blocks,
        }
    }

    /// Returns the total number of blocks currently owned by this slab.
    pub fn total_blocks(&self) -> usize {
        self.total_blocks
    }

    /// Returns the number of blocks currently allocated from this slab.
    pub fn used_blocks(&self) -> usize {
        self.total_blocks - self.free_block_list.len()
    }

    /// Splits `[start_addr, start_addr + slab_size)` into `slab_size / BLK_SIZE`
    /// blocks and pushes them onto the slab's free list.
    ///
    /// # Safety
    ///
    /// `[start_addr, start_addr + slab_size)` must be valid, writable, unused
    /// memory aligned for [`FreeBlock`] and outliving this slab.
    pub unsafe fn grow(&mut self, start_addr: usize, slab_size: usize) {
        let num_of_blocks = slab_size / BLK_SIZE;
        self.total_blocks += num_of_blocks;
        let mut block_list = FreeBlockList::<BLK_SIZE>::new(start_addr, BLK_SIZE, num_of_blocks);
        while let Some(block) = block_list.pop() {
            self.free_block_list.push(block);
        }
    }

    /// Allocates a single block of `BLK_SIZE` bytes from this slab.
    ///
    /// If the free list is empty, requests `SET_SIZE * BLK_SIZE` bytes with
    /// `4096`-byte alignment from `buddy`, splits the chunk into `SET_SIZE`
    /// blocks, and returns one block.
    pub fn allocate(
        &mut self,
        _layout: Layout,
        buddy: &mut buddy_system_allocator::Heap<32>,
    ) -> Result<usize, AllocError> {
        match self.free_block_list.pop() {
            Some(block) => Ok(block.addr()),
            None => {
                let layout =
                    unsafe { Layout::from_size_align_unchecked(SET_SIZE * BLK_SIZE, 4096) };
                if let Ok(ptr) = buddy.alloc(layout) {
                    unsafe {
                        self.grow(ptr.as_ptr() as usize, SET_SIZE * BLK_SIZE);
                    }
                    Ok(self.free_block_list.pop().unwrap().addr())
                } else {
                    Err(AllocError)
                }
            }
        }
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
