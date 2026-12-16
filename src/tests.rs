use super::*;
use alloc::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use core::hint::black_box;
use core::mem::{align_of, size_of};
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;

const HEAP_SIZE: usize = 16 * 4096;
const BIG_HEAP_SIZE: usize = HEAP_SIZE * 10;
const PAGE_ALIGN: usize = 4096;

struct BackingBuffer {
    ptr: NonNull<u8>,
    layout: Layout,
}

impl BackingBuffer {
    fn new(size: usize) -> Self {
        assert!(size > 0);
        let layout = Layout::from_size_align(size, PAGE_ALIGN).unwrap();
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).unwrap_or_else(|| handle_alloc_error(layout));
        Self { ptr, layout }
    }

    fn start_addr(&self) -> usize {
        self.ptr.as_ptr() as usize
    }

    fn size(&self) -> usize {
        self.layout.size()
    }
}

impl Drop for BackingBuffer {
    fn drop(&mut self) {
        unsafe {
            dealloc(self.ptr.as_ptr(), self.layout);
        }
    }
}

struct TestHeap {
    // Declared before `backing` so `heap` is dropped before its backing memory is freed.
    heap: Heap,
    backing: BackingBuffer,
}

impl TestHeap {
    fn new(size: usize) -> Self {
        let backing = BackingBuffer::new(size);
        let heap = unsafe { Heap::new(backing.start_addr(), backing.size()) };
        Self { heap, backing }
    }

    fn contains(&self, addr: usize, size: usize) -> bool {
        let start = self.backing.start_addr();
        let end = start + self.backing.size();
        addr >= start
            && addr
                .checked_add(size)
                .is_some_and(|block_end| block_end <= end)
    }
}

impl Deref for TestHeap {
    type Target = Heap;

    fn deref(&self) -> &Self::Target {
        &self.heap
    }
}

impl DerefMut for TestHeap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.heap
    }
}

fn new_heap() -> TestHeap {
    TestHeap::new(HEAP_SIZE)
}

fn new_big_heap() -> TestHeap {
    TestHeap::new(BIG_HEAP_SIZE)
}

fn assert_valid_alloc(heap: &TestHeap, addr: usize, layout: Layout) {
    assert!(
        heap.contains(addr, layout.size()),
        "allocated address {addr:#x} (size {}) out of heap bounds",
        layout.size()
    );
    assert_eq!(
        addr & (layout.align() - 1),
        0,
        "allocated address {addr:#x} is not aligned to {}",
        layout.align()
    );
}

#[inline(never)]
fn clobber_stack() -> u8 {
    let mut buf = [0xAAu8; 64 * 1024];
    let slot = black_box(&mut buf);
    slot[0] ^ slot[slot.len() - 1]
}

#[test]
fn oom() {
    let mut heap = new_heap();
    let layout = Layout::from_size_align(HEAP_SIZE + 1, align_of::<usize>()).unwrap();
    let addr = heap.allocate(layout);
    assert!(addr.is_err());
}

#[test]
fn allocate_double_usize() {
    let mut heap = new_heap();
    let size = size_of::<usize>() * 2;
    let layout = Layout::from_size_align(size, align_of::<usize>()).unwrap();
    let addr = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, addr, layout);
    unsafe {
        heap.deallocate(addr, layout);
    }
}

#[test]
fn allocate_and_free_double_usize() {
    let mut heap = new_heap();
    let layout = Layout::from_size_align(size_of::<usize>() * 2, align_of::<usize>()).unwrap();
    let addr = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, addr, layout);
    unsafe {
        *(addr as *mut (usize, usize)) = (0xdeafdeadbeafbabe, 0xdeafdeadbeafbabe);
        assert_eq!(
            *(addr as *const (usize, usize)),
            (0xdeafdeadbeafbabe, 0xdeafdeadbeafbabe)
        );

        heap.deallocate(addr, layout);
    }
}

#[test]
fn reallocate_double_usize() {
    let mut heap = new_heap();

    let layout = Layout::from_size_align(size_of::<usize>() * 2, align_of::<usize>()).unwrap();

    let x = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, x, layout);
    unsafe {
        heap.deallocate(x, layout);
    }

    let y = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, y, layout);
    unsafe {
        heap.deallocate(y, layout);
    }

    assert_eq!(x, y);
}

#[test]
fn allocate_multiple_sizes() {
    let mut heap = new_heap();
    let base_size = size_of::<usize>();
    let base_align = align_of::<usize>();

    let layout_1 = Layout::from_size_align(base_size * 2, base_align).unwrap();
    let layout_2 = Layout::from_size_align(base_size * 3, base_align).unwrap();
    let layout_3 = Layout::from_size_align(base_size * 3, base_align * 8).unwrap();
    let layout_4 = Layout::from_size_align(base_size * 10, base_align).unwrap();

    let x = heap.allocate(layout_1).unwrap();
    let y = heap.allocate(layout_2).unwrap();
    let z = heap.allocate(layout_3).unwrap();
    assert_valid_alloc(&heap, x, layout_1);
    assert_valid_alloc(&heap, y, layout_2);
    assert_valid_alloc(&heap, z, layout_3);

    unsafe {
        heap.deallocate(x, layout_1);
    }

    let a = heap.allocate(layout_4).unwrap();
    let b = heap.allocate(layout_1).unwrap();
    assert_valid_alloc(&heap, a, layout_4);
    assert_valid_alloc(&heap, b, layout_1);

    unsafe {
        heap.deallocate(y, layout_2);
        heap.deallocate(z, layout_3);
        heap.deallocate(a, layout_4);
        heap.deallocate(b, layout_1);
    }
}

#[test]
fn allocate_one_4096_block() {
    let mut heap = new_big_heap();
    let base_size = size_of::<usize>();
    let base_align = align_of::<usize>();

    let layout = Layout::from_size_align(base_size * 512, base_align).unwrap();

    let x = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, x, layout);

    unsafe {
        heap.deallocate(x, layout);
    }
}

#[test]
fn allocate_multiple_4096_blocks() {
    let mut heap = new_big_heap();
    let base_size = size_of::<usize>();
    let base_align = align_of::<usize>();

    let layout = Layout::from_size_align(base_size * 512, base_align).unwrap();
    let layout_2 = Layout::from_size_align(base_size * 1024, base_align).unwrap();

    let x = heap.allocate(layout).unwrap();
    let y = heap.allocate(layout).unwrap();
    let z = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, x, layout);
    assert_valid_alloc(&heap, y, layout);
    assert_valid_alloc(&heap, z, layout);

    unsafe {
        heap.deallocate(y, layout);
    }

    let a = heap.allocate(layout).unwrap();
    let b = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, a, layout);
    assert_valid_alloc(&heap, b, layout);

    unsafe {
        heap.deallocate(a, layout);
        heap.deallocate(z, layout);
    }
    let c = heap.allocate(layout_2).unwrap();
    let d = heap.allocate(layout).unwrap();
    assert_valid_alloc(&heap, c, layout_2);
    assert_valid_alloc(&heap, d, layout);
    unsafe {
        *(c as *mut (usize, usize)) = (0xdeafdeadbeafbabe, 0xdeafdeadbeafbabe);
        assert_eq!(
            *(c as *const (usize, usize)),
            (0xdeafdeadbeafbabe, 0xdeafdeadbeafbabe)
        );
        heap.deallocate(x, layout);
        heap.deallocate(b, layout);
        heap.deallocate(c, layout_2);
        heap.deallocate(d, layout);
    }
}

#[test]
fn heap_backing_survives_stack_clobber() {
    let mut small_heap = new_heap();
    let mut big_heap = new_big_heap();

    let small_layout =
        Layout::from_size_align(size_of::<usize>() * 2, align_of::<usize>()).unwrap();
    let slab_4096_layout = Layout::from_size_align(4096, 4096).unwrap();
    let buddy_8192_layout = Layout::from_size_align(8192, align_of::<usize>()).unwrap();

    let small_ptr_1 = small_heap.allocate(small_layout).unwrap();
    let big_slab_ptr_1 = big_heap.allocate(slab_4096_layout).unwrap();
    let big_buddy_ptr_1 = big_heap.allocate(buddy_8192_layout).unwrap();

    assert_valid_alloc(&small_heap, small_ptr_1, small_layout);
    assert_valid_alloc(&big_heap, big_slab_ptr_1, slab_4096_layout);
    assert_valid_alloc(&big_heap, big_buddy_ptr_1, buddy_8192_layout);

    const SMALL_SENTINEL: (usize, usize) = (0x1122_3344, 0x8877_6655);
    const BIG_SLAB_SENTINEL: (usize, usize) = (0xdead_beef, 0x0123_4567);
    const BIG_BUDDY_SENTINEL: (usize, usize) = (0xfeed_face, 0xabcd_ef01);

    unsafe {
        *(small_ptr_1 as *mut (usize, usize)) = SMALL_SENTINEL;
        *(big_slab_ptr_1 as *mut (usize, usize)) = BIG_SLAB_SENTINEL;
        *(big_buddy_ptr_1 as *mut (usize, usize)) = BIG_BUDDY_SENTINEL;
    }

    assert_eq!(black_box(clobber_stack()), 0);

    unsafe {
        assert_eq!(*(small_ptr_1 as *const (usize, usize)), SMALL_SENTINEL);
        assert_eq!(
            *(big_slab_ptr_1 as *const (usize, usize)),
            BIG_SLAB_SENTINEL
        );
        assert_eq!(
            *(big_buddy_ptr_1 as *const (usize, usize)),
            BIG_BUDDY_SENTINEL
        );
    }

    let small_ptr_2 = small_heap.allocate(small_layout).unwrap();
    let big_slab_ptr_2 = big_heap.allocate(slab_4096_layout).unwrap();
    let big_buddy_ptr_2 = big_heap.allocate(buddy_8192_layout).unwrap();

    assert_valid_alloc(&small_heap, small_ptr_2, small_layout);
    assert_valid_alloc(&big_heap, big_slab_ptr_2, slab_4096_layout);
    assert_valid_alloc(&big_heap, big_buddy_ptr_2, buddy_8192_layout);

    assert!(
        small_ptr_1 + small_layout.size() <= small_ptr_2
            || small_ptr_2 + small_layout.size() <= small_ptr_1
    );
    assert!(
        big_slab_ptr_1 + slab_4096_layout.size() <= big_slab_ptr_2
            || big_slab_ptr_2 + slab_4096_layout.size() <= big_slab_ptr_1
    );
    assert!(
        big_buddy_ptr_1 + buddy_8192_layout.size() <= big_buddy_ptr_2
            || big_buddy_ptr_2 + buddy_8192_layout.size() <= big_buddy_ptr_1
    );

    unsafe {
        small_heap.deallocate(small_ptr_1, small_layout);
        small_heap.deallocate(small_ptr_2, small_layout);
        big_heap.deallocate(big_slab_ptr_1, slab_4096_layout);
        big_heap.deallocate(big_slab_ptr_2, slab_4096_layout);
        big_heap.deallocate(big_buddy_ptr_1, buddy_8192_layout);
        big_heap.deallocate(big_buddy_ptr_2, buddy_8192_layout);
    }
}

#[test]
fn over_aligned_small_allocations_route_to_buddy() {
    let mut heap = new_big_heap();

    let slab_boundary = Layout::from_size_align(64, 4096).unwrap();
    assert_eq!(heap.usable_size(slab_boundary), (64, 4096));

    let layouts = [
        Layout::from_size_align(64, 8192).unwrap(),
        Layout::from_size_align(128, 16384).unwrap(),
        Layout::from_size_align(4096, 8192).unwrap(),
    ];

    for layout in layouts {
        assert_eq!(heap.usable_size(layout), (layout.size(), layout.size()));

        let mut addrs = [0usize; 4];
        for i in 0..addrs.len() {
            let addr = heap.allocate(layout).unwrap();
            assert_valid_alloc(&heap, addr, layout);
            for &prev in &addrs[..i] {
                assert!(
                    prev + layout.size() <= addr || addr + layout.size() <= prev,
                    "blocks {prev:#x} and {addr:#x} overlap"
                );
            }
            unsafe {
                *(addr as *mut usize) = (i + 1) * 0x1010_2020;
                *((addr + layout.size() - 1) as *mut u8) = (i + 1) as u8;
            }
            addrs[i] = addr;
        }

        for (i, &addr) in addrs.iter().enumerate() {
            unsafe {
                assert_eq!(*(addr as *const usize), (i + 1) * 0x1010_2020);
                assert_eq!(*((addr + layout.size() - 1) as *const u8), (i + 1) as u8);
                heap.deallocate(addr, layout);
            }
        }

        let reused = heap.allocate(layout).unwrap();
        assert_valid_alloc(&heap, reused, layout);
        unsafe {
            *(reused as *mut usize) = 0x55aa_55aa;
            assert_eq!(*(reused as *const usize), 0x55aa_55aa);
            heap.deallocate(reused, layout);
        }
    }
}

#[test]
fn over_aligned_edge_cases() {
    let mut heap = new_big_heap();

    let zero_over_aligned = Layout::from_size_align(0, 8192).unwrap();
    assert_eq!(heap.usable_size(zero_over_aligned), (0, 0));
    let ptr = heap.allocate(zero_over_aligned).unwrap();
    assert_valid_alloc(&heap, ptr, zero_over_aligned);
    unsafe {
        heap.deallocate(ptr, zero_over_aligned);
    }

    let too_large_align = Layout::from_size_align(64, BIG_HEAP_SIZE.next_power_of_two()).unwrap();
    assert!(heap.allocate(too_large_align).is_err());

    #[cfg(target_pointer_width = "64")]
    {
        let exceed_order = Layout::from_size_align(64, 1usize << 32).unwrap();
        assert!(heap.allocate(exceed_order).is_err());
    }
}

#[test]
fn heap_memory_stats_and_add_memory() {
    // Declare `extra` before `heap` so `heap` is dropped before `extra` is freed.
    let extra = BackingBuffer::new(HEAP_SIZE);
    let mut heap = new_big_heap();

    assert_eq!(heap.total_bytes(), BIG_HEAP_SIZE);
    assert_eq!(heap.used_bytes(), 0);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE);

    let small_layout = Layout::from_size_align(16, 8).unwrap();
    let slab_4096_layout = Layout::from_size_align(4096, 8).unwrap();
    let buddy_large_layout = Layout::from_size_align(6000, 8).unwrap();
    let buddy_aligned_layout = Layout::from_size_align(64, 8192).unwrap();

    let s1 = heap.allocate(small_layout).unwrap();
    assert_eq!(heap.total_bytes(), BIG_HEAP_SIZE);
    assert_eq!(heap.used_bytes(), 64);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE - 64);

    let s2 = heap.allocate(small_layout).unwrap();
    let p4k = heap.allocate(slab_4096_layout).unwrap();
    assert_eq!(heap.total_bytes(), BIG_HEAP_SIZE);
    assert_eq!(heap.used_bytes(), 128 + 4096);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE - (128 + 4096));

    let b1 = heap.allocate(buddy_large_layout).unwrap();
    let b2 = heap.allocate(buddy_aligned_layout).unwrap();
    assert_eq!(heap.total_bytes(), BIG_HEAP_SIZE);
    assert_eq!(heap.used_bytes(), 128 + 4096 + 8192 + 8192);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE - heap.used_bytes());

    unsafe {
        heap.deallocate(s1, small_layout);
    }
    assert_eq!(heap.used_bytes(), 64 + 4096 + 8192 + 8192);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE - heap.used_bytes());

    unsafe {
        heap.deallocate(b1, buddy_large_layout);
    }
    assert_eq!(heap.used_bytes(), 64 + 4096 + 8192);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE - heap.used_bytes());

    unsafe {
        heap.deallocate(s2, small_layout);
        heap.deallocate(p4k, slab_4096_layout);
        heap.deallocate(b2, buddy_aligned_layout);
    }
    assert_eq!(heap.total_bytes(), BIG_HEAP_SIZE);
    assert_eq!(heap.used_bytes(), 0);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE);

    unsafe {
        heap.add_memory(extra.start_addr(), extra.size());
    }
    assert_eq!(heap.total_bytes(), BIG_HEAP_SIZE + HEAP_SIZE);
    assert_eq!(heap.used_bytes(), 0);
    assert_eq!(heap.available_bytes(), BIG_HEAP_SIZE + HEAP_SIZE);
}
