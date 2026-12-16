# ax_slab_allocator 架构与源码深度分析

本文档基于 `ax_slab_allocator` `0.4.0` 当前仓库代码编写，涵盖仓库结构、两级分配架构、核心数据结构与算法流程、统计模型与时间复杂度分析，以及代码评审中发现的隐患与改进建议。

---

## 1. 仓库结构与演进背景

### 1.1 文件清单

| 文件 | 行数 | 职责说明 |
| --- | --- | --- |
| [Cargo.toml](../Cargo.toml) | 16 | 包元信息与依赖声明：`edition = "2021"`，仅依赖 `buddy_system_allocator = "0.12"`（`default-features = false`）。 |
| [src/lib.rs](../src/lib.rs) | 315 | Crate 根模块：`#![no_std]` 声明、错误类型 `AllocError`、路由枚举 `HeapAllocator`、核心分配器 `Heap` 及对外公开 API。 |
| [src/slab.rs](../src/slab.rs) | 158 | 内部 Slab 模块：定长块 `Slab<const BLK_SIZE: usize>`、侵入式空闲链表 `FreeBlockList<const BLK_SIZE: usize>` 与链表节点 `FreeBlock`。 |
| [src/tests.rs](../src/tests.rs) | 469 | 单元测试模块（仅 `#[cfg(test)]` 编译）：包含 11 个测试用例，基于堆分配 RAII 容器 `TestHeap`，覆盖小块分配/释放/复用、多尺寸混合、OOM、4096/8192 字节分配、栈覆写回归、大对齐小块路由、内存统计与 `add_memory`。 |
| [.github/workflows/ci.yml](../.github/workflows/ci.yml) | 55 | GitHub Actions CI：多目标检查（`x86_64-unknown-linux-gnu`、`x86_64-unknown-none`、`riscv64gc-unknown-none-elf`、`aarch64-unknown-none-softfloat`），含 `fmt`、`clippy`、`test` 与严格 `rustdoc` 构建。 |

### 1.2 版本演进（`0.3.1` → `0.4.0`）

通过提交历史可见：
1. **初始提交（`v0.3.1`）**：引入自上游 `weclaw1/slab_allocator`，在 ArceOS 改造中已将原先的 `linked_list_allocator` 替换为 `buddy_system_allocator`（`0.10`），但当时仍保留 `#![feature(allocator_api)]` 并直接复用 `alloc::alloc::AllocError`。
2. **发布提交（`0.4.0`）**：
   - 更名为 `ax_slab_allocator`，仓库指向 `arceos-org/ax_slab_allocator`；
   - 移除 `#![feature(allocator_api)]`，新增独立公开结构体 `pub struct AllocError;`，从而去除对不稳定 `allocator_api` 特性的依赖；
   - 将 `buddy_system_allocator` 升级至 `0.12`。
3. **后续加固与修复（`0.4.0` 之后）**：
   - 统一修正 `src/lib.rs`、`src/slab.rs` 中的 Rustdoc 注释；
   - 将 `src/tests.rs` 中的测试堆从局部栈数组重构为堆分配 RAII `TestHeap`，消除栈悬垂指针 UB；
   - 修复 `Heap::layout_to_allocator` 对 `size <= 4096 && align > 4096` 请求的路由漏洞，改按 `size.max(align)` 分档并转交 `BuddyAllocator`；
   - 修复 `Heap::total_bytes()` 与 `Heap::used_bytes()` 的双重计数问题，移除冗余 `Slab::total_blocks` 字段并改由 `Slab::free_blocks()` 计算。

---

## 2. 总体架构设计

`ax_slab_allocator` 采用**“多档位 Slab 前端 + Buddy 系统后端”**的两级混合架构。

```mermaid
flowchart LR
    subgraph Client["调用方 (Kernel / GlobalAlloc Wrapper)"]
        A["allocate(layout)"]
        D["deallocate(ptr, layout)"]
        M["add_memory(start, size)"]
    end

    subgraph Heap["ax_slab_allocator::Heap"]
        R["layout_to_allocator(&layout)"]
        S64["Slab<64>"]
        S128["Slab<128>"]
        S256["Slab<256>"]
        S512["Slab<512>"]
        S1024["Slab<1024>"]
        S2048["Slab<2048>"]
        S4096["Slab<4096>"]
        Buddy["buddy_system_allocator::Heap<32>"]
    end

    A --> R
    D --> R
    R -->|"<= 64"| S64
    R -->|"<= 128"| S128
    R -->|"<= 256"| S256
    R -->|"<= 512"| S512
    R -->|"<= 1024"| S1024
    R -->|"<= 2048"| S2048
    R -->|"max(size, align) <= 4096"| S4096
    R -->|"size > 4096 || align > 4096"| Buddy

    S64 -.->|"按需申请 4 KiB"| Buddy
    S128 -.->|"按需申请 8 KiB"| Buddy
    S256 -.->|"按需申请 16 KiB"| Buddy
    S512 -.->|"按需申请 32 KiB"| Buddy
    S1024 -.->|"按需申请 64 KiB"| Buddy
    S2048 -.->|"按需申请 128 KiB"| Buddy
    S4096 -.->|"按需申请 256 KiB"| Buddy
    M --> Buddy
```

### 设计要点

1. **所有初始内存统一托管给 Buddy 池**：
   - `Heap::new` 创建的 7 个 `Slab` 实例全部通过 `Slab::<BLK_SIZE>::new(0, 0)` 初始化，即初始时**没有任何预先保留给小对象的内存**。
   - 传入的整段初始内存通过 `buddy_allocator.init(heap_start_addr, heap_size)` 交给 `buddy_system_allocator::Heap<32>` 管理。
2. **全局常量约束**：
   - `SET_SIZE: usize = 64`：任意档位的 `Slab<BLK_SIZE>` 空闲链表耗尽时，一次性向 `buddy_allocator` 申请 `64 * BLK_SIZE` 字节，再切分成 `64` 个固定大小的块加入空闲链表。
   - `MIN_HEAP_SIZE: usize = 0x8000`（32 KiB，即 8 个 4 KiB 页）：`Heap::new` 强制要求初始 `heap_size >= 0x8000` 且为 `0x8000` 的整数倍；`heap_start_addr` 必须按 `4096` 字节对齐。
   - `Heap::add_memory` 对追加内存放宽为起始地址和大小均为 `4096` 字节的整数倍。

---

## 3. 逐模块与核心路径解析

### 3.1 分配路由策略：`Heap::layout_to_allocator`

`Heap::layout_to_allocator` 同时依据 `layout.size()` 与 `layout.align()` 进行路由匹配：

```text
match layout.size().max(layout.align()):
    0..=64      -> Slab64Bytes
    65..=128    -> Slab128Bytes
    129..=256   -> Slab256Bytes
    257..=512   -> Slab512Bytes
    513..=1024  -> Slab1024Bytes
    1025..=2048 -> Slab2048Bytes
    2049..=4096 -> Slab4096Bytes
    _           -> BuddyAllocator
```

各档位规格及单次向 Buddy 扩容的申请量如下：

| 路由档位 | 适用条件 | 块大小 (`BLK_SIZE`) | 单次扩容申请量 (`64 * BLK_SIZE`) |
| --- | --- | --- | --- |
| `Slab64Bytes` | `size <= 64 && align <= 64` | 64 B | 4 KiB (1 页) |
| `Slab128Bytes` | `size <= 128 && align <= 128` | 128 B | 8 KiB (2 页) |
| `Slab256Bytes` | `size <= 256 && align <= 256` | 256 B | 16 KiB (4 页) |
| `Slab512Bytes` | `size <= 512 && align <= 512` | 512 B | 32 KiB (8 页，等于 `MIN_HEAP_SIZE`) |
| `Slab1024Bytes` | `size <= 1024 && align <= 1024` | 1024 B | 64 KiB (16 页) |
| `Slab2048Bytes` | `size <= 2048 && align <= 2048` | 2048 B | 128 KiB (32 页) |
| `Slab4096Bytes` | `size <= 4096 && align <= 4096`（`max > 2048`） | 4096 B | 256 KiB (64 页) |
| `BuddyAllocator` | `size > 4096 || align > 4096` | 按 2 的幂向上对齐 | 由 Buddy 池直接拆分 |

**路由逻辑的隐含契约**：
- 对于 `size <= 4096` 且 `align <= 4096` 的情况，路由出的 `Slab<BLK_SIZE>` 满足 `BLK_SIZE >= max(size, align)`。由于 `BLK_SIZE` 为 2 的幂次且整除 `4096`，只要 Slab 从 Buddy 申请到的基址满足 `4096` 对齐，切分出来的第 `i` 个块地址 `start_addr + i * BLK_SIZE` 也必然满足 `BLK_SIZE` 对齐，从而保证满足 `layout.align()`。
- **大对齐小块路由**：当 `size <= 4096 && align > 4096` 时，`size.max(align) > 4096` 会直接命中 `_ => BuddyAllocator` 分支，由 `buddy_system_allocator` 分配按 `align` 对齐的 2 的幂次块，保证对齐语义不被破坏。
- **零大小分配（ZST）**：若传入 `size == 0, align <= 64`，会落入 `Slab64Bytes` 并消耗一个 64 字节块；若 `size == 0, align > 4096`，则路由至 `BuddyAllocator` 并按对齐要求分配块。

### 3.2 `Slab<BLK_SIZE>` 与侵入式空闲链表

`src/slab.rs` 定义了三个核心类型：

1. **`FreeBlock`**：
   ```rust
   struct FreeBlock {
       next: Option<&'static mut FreeBlock>,
   }
   ```
   每个空闲块被直接视作一个 `FreeBlock`，在其首部写入指向下一个空闲块的裸指针/静态可变引用（在 64 位架构上占 8 字节，在 32 位架构上占 4 字节；因为最小 `BLK_SIZE = 64`，完全容纳得下，无额外外部节点分配）。

2. **`FreeBlockList<const BLK_SIZE: usize>`**：
   - 维护链表长度 `len: usize` 与头指针 `head: Option<&'static mut FreeBlock>`。
   - `push` 与 `pop` 均为经典头插/头出（LIFO）操作，复杂度 `O(1)`。
   - **地址顺序特性（两次头插引起的顺序反转）**：
     - `FreeBlockList::new(start_addr, block_size, num_of_blocks)` 从 `i = num_of_blocks - 1` 倒序向 `0` 调用 `new_list.push(...)`，使得新建链表 `block_list` 头部是第 `0` 块（最低地址 `start_addr`）。
     - 随后 `Slab::grow` 执行 `while let Some(block) = block_list.pop() { self.free_block_list.push(block); }`，依次弹出第 `0` 块到第 `63` 块并头插进 `self.free_block_list`。
     - **最终结果**：`self.free_block_list` 的链表头是最末端的高地址块（`start_addr + 63 * BLK_SIZE`），首次连续分配按高地址向低地址递减发放；而释放后再分配则按 LIFO 优先复用最近释放的地址（单元测试 `reallocate_double_usize` 即验证了紧邻释放后的二次分配返回同一地址）。

3. **`Slab::allocate` 与 `Slab::deallocate`**：
   - **分配**：先尝试 `self.free_block_list.pop()`；若为空，构造 `Layout::from_size_align_unchecked(SET_SIZE * BLK_SIZE, 4096)` 向 `buddy` 请求连续块；成功后通过 `self.grow` 切分出 `64` 个块并立即 `pop()` 一个返回。注意参数 `_layout` 在函数体内完全未使用。
   - **释放**：`Slab::deallocate(ptr)` 直接将 `ptr as *mut FreeBlock` 强转后 `push` 回 `self.free_block_list`。**Slab 永远不会将全空的批次内存归还给 `buddy_allocator`**。

### 3.3 大块分配与 `buddy_system_allocator::Heap<32>`

`ax_slab_allocator::Heap` 内部持有 `buddy_system_allocator::Heap<32>`（版本 `0.12.0`），其关键内部行为如下：

- **最大块阶数**：泛型参数 `ORDER = 32` 表示最大支持阶数为 `ORDER - 1 = 31`，即单个可分配块上限为 $2^{31}$ 字节（2 GiB）。若加入超过 2 GiB 的连续区域，`add_to_heap` 会将其拆分为多个不超过 2 GiB 的幂次块，因此单次分配请求无法超过 2 GiB。
- **区间入堆裁剪**：`add_to_heap(start, end)` 会将 `start` 向上对齐、`end` 向下对齐至 `size_of::<usize>()`，然后利用 `min(lowbit, prev_power_of_two(end - current_start))` 将区间拆分成若干地址与其自身大小对齐的 2 的幂次空闲块并放入 `free_list[order]`，同时累加到 `self.total`。
- **分配逻辑 (`alloc`)**：将请求尺寸向上取整至 `size = max(layout.size().next_power_of_two(), max(layout.align(), size_of::<usize>()))`，从对应 `class = size.trailing_zeros()` 开始向上查找第一个非空 `free_list[i]`，逐级二分拆块（buddy split），并更新统计量 `user += layout.size()` 与 `allocated += size`。
- **释放逻辑 (`dealloc`)**：将块插回 `free_list[class]` 后进入合并循环：通过 `buddy = current_ptr ^ (1 << current_class)` 计算伙伴地址，**线性遍历** `free_list[current_class]` 查找伙伴节点，找到则弹出并合并升级到 `current_class + 1`，直至找不到空闲伙伴或到达最大阶数；最后扣除 `user` 和 `allocated`。

### 3.4 状态流转示意

```mermaid
sequenceDiagram
    participant Caller as 调用方
    participant Heap as Heap
    participant Slab as Slab<64>
    participant Buddy as Buddy Heap<32>

    Note over Heap,Buddy: Heap::new(start, size): 所有 Slab 为空, 内存全在 Buddy 中
    Caller->>Heap: allocate(Layout(16, 8))
    Heap->>Slab: allocate()
    Slab->>Slab: free_block_list.pop() == None
    Slab->>Buddy: alloc(4096, align=4096)
    Buddy-->>Slab: Ok(chunk_ptr)
    Slab->>Slab: grow(chunk_ptr, 4096) -> free_blocks += 64
    Slab-->>Heap: Ok(block_63_addr)
    Heap-->>Caller: Ok(block_63_addr)

    Caller->>Heap: deallocate(block_63_addr, Layout(16, 8))
    Heap->>Slab: deallocate(block_63_addr)
    Slab->>Slab: free_block_list.push(block_63)

    Caller->>Heap: allocate(Layout(8192, 8))
    Heap->>Buddy: alloc(8192, 8)
    Buddy-->>Heap: Ok(large_ptr)
    Heap-->>Caller: Ok(large_ptr)
```

---

## 4. 内存统计模型与复杂度分析

### 4.1 统计函数语义剖析

`Heap` 提供了三个只读统计方法（均直接读取内存字段，不做链表遍历）：

1. **`total_bytes(&self)`**：
   $$\text{total\_bytes} = \text{buddy}.\text{stats\_total\_bytes}()$$
   直接返回底层 `buddy_allocator` 管理的全部内存字节数（等于通过 `Heap::new` 与 `Heap::add_memory` 累计传入的有效字节总数，不会随 Slab 扩容而重复计算）。

2. **`used_bytes(&self)`**：
   $$\text{used\_bytes} = \text{buddy}.\text{stats\_alloc\_actual}() - \sum_{k \in \{64..4096\}} (\text{slab}_k.\text{free\_blocks}() \times k)$$
   `buddy.stats_alloc_actual()` 包含直接经由 Buddy 分配的块（按 2 的幂向上对齐）以及划拨给各 Slab 的整批扩容块；扣除各 Slab 空闲链表中尚未借出的空闲块字节 $\sum (\text{slab}_k.\text{free\_blocks}() \times k)$ 后，即为当前实际已借出的总字节数（Slab 分配按 `BLK_SIZE` 计入，Buddy 分配按实际 2 的幂块大小计入，无双重计数）。

3. **`available_bytes(&self)`**：
   $$\text{available\_bytes} = \text{total\_bytes} - \text{used\_bytes} = \sum_{k \in \{64..4096\}} (\text{slab}_k.\text{free\_blocks}() \times k) + (\text{buddy\_total} - \text{buddy\_allocated})$$
   真实等于“各 Slab 链表中尚未借出的空闲字节 + Buddy 池中尚未分配的空闲字节”。

### 4.2 时间复杂度对比

| 操作 | 路径 | 实际时间复杂度 | 说明 |
| --- | --- | --- | --- |
| `allocate` | Slab 命中 | `O(1)` | 单次链表 `pop`。 |
| `allocate` | Slab 扩容 | `O(SET_SIZE + ORDER)` = `O(1)` | 向 Buddy 申请 1 块（最多拆分 `31` 次），固定切分并插入 `64` 个节点。 |
| `allocate` | Buddy (`size > 4096 \|\| align > 4096`) | `O(ORDER)` = `O(1)` | `ORDER = 32` 为编译期常量，最多扫描与拆分 `31` 级链表。 |
| `deallocate` | Slab (`size <= 4096 && align <= 4096`) | `O(1)` | 单次链表 `push`。 |
| `deallocate` | Buddy (`size > 4096 \|\| align > 4096`) | `O(k)` / 最坏 `O(n)` | 合并伙伴时需线性遍历对应阶数 `free_list[class]` 中的空闲块，其中 `k` 为同阶空闲块数量。 |
| `total/used/available_bytes` | 统计 | `O(1)` | 直接加减 7 个整型计数器与 Buddy 统计字段。 |

---

## 5. 单元测试与 CI 配置分析

### 5.1 单元测试覆盖现状（`src/tests.rs`）

当前共有 11 个单元测试，使用基于堆分配的 RAII 容器 `TestHeap`（`new_heap()` 为 64 KiB、`new_big_heap()` 为 640 KiB），64 位平台上运行语义如下：

| 测试用例 | 测试布局（64 位） | 命中分配器 | 验证内容 |
| --- | --- | --- | --- |
| `oom` | `HEAP_SIZE + 1`（65537 B） | `BuddyAllocator` | 超出堆容量时返回 `Err(AllocError)`。 |
| `allocate_double_usize` | `16 B, align 8` | `Slab<64>` | 验证基本小块分配、边界与对齐后释放。 |
| `allocate_and_free_double_usize` | `16 B, align 8` | `Slab<64>` | 验证写入魔数 `0xdeafdeadbeafbabe` 并回读后释放。 |
| `reallocate_double_usize` | `16 B, align 8` | `Slab<64>` | 验证释放后立即再次分配返回同一地址（LIFO）。 |
| `allocate_multiple_sizes` | `16B/8`, `24B/8`, `24B/64`, `80B/8` | `Slab<64>`, `Slab<128>` | 验证对齐影响分档（`24B, align 64` 仍入 `Slab<64>`）及多档位交错分配释放。 |
| `allocate_one_4096_block` | `4096 B, align 8` | `Slab<4096>` | 使用 640 KiB 的 `new_big_heap()`，验证 4096 字节块分配、对齐与释放。 |
| `allocate_multiple_4096_blocks` | `4096 B` 与 `8192 B` | `Slab<4096>`, `BuddyAllocator` | 验证多次 4096 字节分配释放与 8192 字节大块写入、回读及清理。 |
| `heap_backing_survives_stack_clobber` | `16 B`、`4096 B`、`8192 B` | `Slab<64>`, `Slab<4096>`, `BuddyAllocator` | 写入哨兵并覆写 64 KiB 栈帧后验证数据完好及后续分配非重叠。 |
| `over_aligned_small_allocations_route_to_buddy` | `64B/4096`, `64B/8192`, `128B/16384`, `4096B/8192` | `Slab<4096>`, `BuddyAllocator` | 校验 `4096` 对齐边界与 `align > 4096` 连续多块分配的对齐、非重叠及 `usable_size`。 |
| `over_aligned_edge_cases` | `0B/8192`, `64B/1MiB`, `64B/4GiB` | `BuddyAllocator` | 验证 ZST 大对齐分配释放，以及超出堆容量或 Buddy 最大阶数时安全返回 `Err(AllocError)`。 |
| `heap_memory_stats_and_add_memory` | `16B/8`, `4096B/8`, `6000B/8`, `64B/8192` | `Slab<64>`, `Slab<4096>`, `BuddyAllocator` | 验证分配/释放全过程中 `total_bytes`/`used_bytes`/`available_bytes` 精确性，以及 `add_memory` 扩容统计。 |

**测试覆盖缺口**：
- 未覆盖 `Slab<256>`、`Slab<512>`、`Slab<1024>`、`Slab<2048>`；
- 未测试 Slab 耗尽 64 个块并触发第二次向 Buddy 扩容的场景，也未测试小块分配导致 OOM；
- 未专门测试大块 `BuddyAllocator` 释放后的伙伴合并行为；
- 在 32 位目标上，`base_size = 4`，`allocate_one_4096_block` 实际只测试 `2048` 字节（`Slab<2048>`），`allocate_multiple_4096_blocks` 实际只测试 `4096` 字节（`Slab<4096>`），未能覆盖 `BuddyAllocator` 大块分配路径。

### 5.2 CI 流水线要求（`.github/workflows/ci.yml`）

- 使用 `nightly` 工具链，覆盖 4 个目标三元组：
  - `x86_64-unknown-linux-gnu`（唯一执行 `cargo test` 的目标）
  - `x86_64-unknown-none`
  - `riscv64gc-unknown-none-elf`
  - `aarch64-unknown-none-softfloat`
- 检查项包括：`cargo fmt --all -- --check`、`cargo clippy --all-features -- -A clippy::new_without_default`、`cargo build --all-features`。
- 独立的 `doc` 任务设置 `RUSTDOCFLAGS: -D rustdoc::broken_intra_doc_links -D missing-docs`，并将生成文档自动部署到 `gh-pages`。

---

## 6. 代码评审发现：已知问题、潜在隐患与改进建议

### 6.1 【容量与碎片权衡】最小堆大小与 Slab 扩容粒度不匹配

- `MIN_HEAP_SIZE = 0x8000`（32 KiB）仅能满足 `Slab<64>`（4 KiB）、`Slab<128>`（8 KiB）、`Slab<256>`（16 KiB）和 `Slab<512>`（32 KiB）的单次扩容。
- 若一个恰好按 `MIN_HEAP_SIZE` 初始化的 32 KiB 堆尝试分配 `513` 字节（进入 `Slab<1024>`，单次需 64 KiB）、`1025` 字节（需 128 KiB）或 `2049` 字节（需 256 KiB），即便堆内完全空余也会直接 OOM。
- 同时由于 Slab 不会向 Buddy 归还空闲批次，在先大量分配小对象后全部释放、再分配大对象的场景下，内存会被永久锁死在对应档位的 `FreeBlockList` 中。

### 6.2 【代码清理与杂项】

- **过时描述**：`src/lib.rs`、`src/slab.rs` 的注释均已随后续修复同步更新，目前仅 `Cargo.toml` 的 `description` 字段仍遗留 `"linked list for blocks larger than 4096 bytes"` 的早期表述（保留待后续版本发布时统一更新）。
- **死代码**：`Heap::_grow` 为私有未使用方法（依靠下划线前缀抑制未使用警告）；`FreeBlockList::is_empty` 同样通过 `#[allow(dead_code)]` 保留。
- **`usable_size` 精度差异**：对于走 Buddy 的请求（`size > 4096 || align > 4096`），`usable_size` 返回 `(layout.size(), layout.size())`，但 `buddy_system_allocator` 内部实际分配的是 `max(layout.size().next_power_of_two(), max(layout.align(), size_of::<usize>()))` 字节。
- **`AllocError` Trait 缺失**：当前 `AllocError` 仅派生了 `Copy, Clone, PartialEq, Eq, Debug`，未实现 `core::fmt::Display` 或 `core::error::Error`（在 Rust `1.81+` `core::error::Error` 已稳定）。
- **Clippy 提示**：在较新 Rust 工具链（如 `rustc 1.99.0`）下运行 `cargo clippy` 会提示 `manual_is_multiple_of`（`src/lib.rs` 中多处 `% 4096 == 0` / `% MIN_HEAP_SIZE == 0`）与 `manual_inspect`（`src/slab.rs` `FreeBlockList::pop` 中的 `.take().map(...)`）；`src/tests.rs` 已保持零 Clippy 警告。
