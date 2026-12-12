# ax_slab_allocator 架构与源码深度分析

本文档基于 `ax_slab_allocator` `0.4.0` 当前仓库代码编写，涵盖仓库结构、两级分配架构、核心数据结构与算法流程、统计模型与时间复杂度分析，以及代码评审中发现的隐患与改进建议。

---

## 1. 仓库结构与演进背景

### 1.1 文件清单

| 文件 | 行数 | 职责说明 |
| --- | --- | --- |
| [Cargo.toml](../Cargo.toml) | 16 | 包元信息与依赖声明：`edition = "2021"`，仅依赖 `buddy_system_allocator = "0.12"`（`default-features = false`）。 |
| [src/lib.rs](../src/lib.rs) | 334 | Crate 根模块：`#![no_std]` 声明、错误类型 `AllocError`、路由枚举 `HeapAllocator`、核心分配器 `Heap` 及对外公开 API。 |
| [src/slab.rs](../src/slab.rs) | 166 | 内部 Slab 模块：定长块 `Slab<const BLK_SIZE: usize>`、侵入式空闲链表 `FreeBlockList<const BLK_SIZE: usize>` 与链表节点 `FreeBlock`。 |
| [src/tests.rs](../src/tests.rs) | 163 | 单元测试模块（仅 `#[cfg(test)]` 编译）：包含 7 个测试用例，覆盖小块分配/释放/复用、多尺寸混合、OOM 与 4096/8192 字节分配。 |
| [.github/workflows/ci.yml](../.github/workflows/ci.yml) | 55 | GitHub Actions CI：多目标检查（`x86_64-unknown-linux-gnu`、`x86_64-unknown-none`、`riscv64gc-unknown-none-elf`、`aarch64-unknown-none-softfloat`），含 `fmt`、`clippy`、`test` 与严格 `rustdoc` 构建。 |

### 1.2 版本演进（`0.3.1` → `0.4.0`）

通过提交历史可见：
1. **初始提交（`v0.3.1`）**：引入自上游 `weclaw1/slab_allocator`，在 ArceOS 改造中已将原先的 `linked_list_allocator` 替换为 `buddy_system_allocator`（`0.10`），但当时仍保留 `#![feature(allocator_api)]` 并直接复用 `alloc::alloc::AllocError`。
2. **发布提交（`0.4.0`）**：
   - 更名为 `ax_slab_allocator`，仓库指向 `arceos-org/ax_slab_allocator`；
   - 移除 `#![feature(allocator_api)]`，新增独立公开结构体 `pub struct AllocError;`，从而去除对不稳定 `allocator_api` 特性的依赖；
   - 将 `buddy_system_allocator` 升级至 `0.12`；
   - 保持源码其余逻辑与上游一致，但部分旧 docstring 仍遗留 `"linked list allocator"` 等早期表述。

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
    R -->|"<= 4096 (else)"| S4096
    R -->|"> 4096"| Buddy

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
if layout.size() > 4096                    -> BuddyAllocator
else if size <= 64   && align <= 64        -> Slab64Bytes
else if size <= 128  && align <= 128       -> Slab128Bytes
else if size <= 256  && align <= 256       -> Slab256Bytes
else if size <= 512  && align <= 512       -> Slab512Bytes
else if size <= 1024 && align <= 1024      -> Slab1024Bytes
else if size <= 2048 && align <= 2048      -> Slab2048Bytes
else                                       -> Slab4096Bytes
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
| `Slab4096Bytes` | 其余 `size <= 4096` 请求 | 4096 B | 256 KiB (64 页) |
| `BuddyAllocator` | `size > 4096` | 按 2 的幂向上对齐 | 由 Buddy 池直接拆分 |

**路由逻辑的隐含契约**：
- 对于 `size <= 4096` 且 `align <= 4096` 的情况，路由出的 `Slab<BLK_SIZE>` 满足 `BLK_SIZE >= max(size, align)`。由于 `BLK_SIZE` 为 2 的幂次且整除 `4096`，只要 Slab 从 Buddy 申请到的基址满足 `4096` 对齐，切分出来的第 `i` 个块地址 `start_addr + i * BLK_SIZE` 也必然满足 `BLK_SIZE` 对齐，从而保证满足 `layout.align()`。
- **边界漏洞**：`else` 分支未检查 `layout.align() <= 4096`，导致 `size <= 4096 && align > 4096` 的请求被错误地送入 `Slab4096Bytes`（详见第 6.2 节）。
- **零大小分配（ZST）**：若传入 `size == 0, align <= 64`，会落入 `Slab64Bytes` 并消耗一个 64 字节块（不会返回空地址或跳过分配）。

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
    Slab->>Slab: grow(chunk_ptr, 4096) -> total_blocks += 64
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
   $$\text{total\_bytes} = \sum_{k \in \{64..4096\}} (\text{slab}_k.\text{total\_blocks} \times k) + \text{buddy}.\text{stats\_total\_bytes}()$$
   注意：`buddy.stats_total_bytes()` 始终等于传入 `init` 与 `add_memory` 的总有效字节数，**不会在 `buddy.alloc` 时扣减**；因此每当任意 Slab 向 Buddy 扩容一次，`total_bytes()` 就会增加 `64 * BLK_SIZE`，产生**双重计数**。

2. **`used_bytes(&self)`**：
   $$\text{used\_bytes} = \sum_{k \in \{64..4096\}} (\text{slab}_k.\text{used\_blocks} \times k) + \text{buddy}.\text{stats\_alloc\_actual}()$$
   注意：`buddy.stats_alloc_actual()` 已经把划拨给各 Slab 的整块 `64 * BLK_SIZE` 计算为“已实际分配”，在此基础上再加上 `slab_k.used_blocks * k`，同样导致**双重计数**。

3. **`available_bytes(&self)`**：
   $$\text{available\_bytes} = \text{total\_bytes} - \text{used\_bytes} = \sum_{k} (\text{slab}_k.\text{free\_blocks} \times k) + (\text{buddy\_total} - \text{buddy\_allocated})$$
   **意外抵消**：虽然 `total_bytes()` 和 `used_bytes()` 各自都多算了“已划拨给 Slab 的全部字节数”，但二者做差时这部分重复项正好互相抵消，因此 `available_bytes()` 的数值**真实等于**“各 Slab 链表中尚未借出的空闲字节 + Buddy 池中尚未分配的空闲字节”。

### 4.2 时间复杂度对比

源码注释中部分方法沿用了早期链表分配器的 `O(n)` 描述，实际复杂度如下表：

| 操作 | 路径 | 实际时间复杂度 | 源码注释声称 | 说明 |
| --- | --- | --- | --- | --- |
| `allocate` | Slab 命中 | `O(1)` | `O(1)` | 单次链表 `pop`。 |
| `allocate` | Slab 扩容 | `O(SET_SIZE + ORDER)` = `O(1)` | `O(1)` | 向 Buddy 申请 1 块（最多拆分 `31` 次），固定切分并插入 `64` 个节点。 |
| `allocate` | Buddy (`> 4096`) | `O(ORDER)` = `O(1)` | `O(n)`（过时） | `ORDER = 32` 为编译期常量，最多扫描与拆分 `31` 级链表，并非 `O(n)`。 |
| `deallocate` | Slab (`<= 4096`) | `O(1)` | `O(1)` | 单次链表 `push`。 |
| `deallocate` | Buddy (`> 4096`) | `O(k)` / 最坏 `O(n)` | `O(n)` | 合并伙伴时需线性遍历对应阶数 `free_list[class]` 中的空闲块，其中 `k` 为同阶空闲块数量。 |
| `total/used/available_bytes` | 统计 | `O(1)` | — | 直接加减 7 个整型计数器与 Buddy 统计字段。 |

---

## 5. 单元测试与 CI 配置分析

### 5.1 单元测试覆盖现状（`src/tests.rs`）

当前共有 7 个单元测试，64 位平台上运行语义如下：

| 测试用例 | 测试布局（64 位） | 命中分配器 | 验证内容 |
| --- | --- | --- | --- |
| `oom` | `HEAP_SIZE + 1`（65537 B） | `BuddyAllocator` | 超出堆容量时返回 `Err(AllocError)`。 |
| `allocate_double_usize` | `16 B, align 8` | `Slab<64>` | 验证基本小块分配成功。 |
| `allocate_and_free_double_usize` | `16 B, align 8` | `Slab<64>` | 验证写入魔数 `0xdeafdeadbeafbabe` 后释放。 |
| `reallocate_double_usize` | `16 B, align 8` | `Slab<64>` | 验证释放后立即再次分配返回同一地址（LIFO）。 |
| `allocate_multiple_sizes` | `16B/8`, `24B/8`, `24B/64`, `80B/8` | `Slab<64>`, `Slab<128>` | 验证对齐影响分档（`24B, align 64` 仍入 `Slab<64>`）及多档位交错分配释放。 |
| `allocate_one_4096_block` | `4096 B, align 8` | `Slab<4096>` | 使用 640 KiB 的 `TestBigHeap`，验证 4096 字节块分配与释放。 |
| `allocate_multiple_4096_blocks` | `4096 B` 与 `8192 B` | `Slab<4096>`, `BuddyAllocator` | 验证多次 4096 字节分配释放与 8192 字节大块写入。 |

**测试覆盖缺口**：
- 未测试 `Heap::add_memory` 动态扩容；
- 未测试 `Heap::usable_size`、`total_bytes`、`used_bytes`、`available_bytes`；
- 未覆盖 `Slab<256>`、`Slab<512>`、`Slab<1024>`、`Slab<2048>`；
- 未测试 Slab 耗尽 64 个块并触发第二次向 Buddy 扩容的场景，也未测试小块分配导致 OOM；
- 未测试 `size == 0`、`align > 4096` 与大块 `BuddyAllocator` 释放合并；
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

### 6.1 【高危 / 测试 UB】`new_heap()` 与 `new_big_heap()` 的栈悬垂指针

在 [src/tests.rs](../src/tests.rs) 中：

```rust
fn new_heap() -> Heap {
    let test_heap = TestHeap {
        heap_space: [0u8; HEAP_SIZE],
    };
    let heap = unsafe { Heap::new(&test_heap.heap_space[0] as *const u8 as usize, HEAP_SIZE) };
    heap
}
```

`test_heap` 是创建在 `new_heap()`（64 KiB）或 `new_big_heap()`（640 KiB）**函数局部栈帧**上的临时变量。函数返回 `Heap` 后，`test_heap` 的栈内存即失效，但返回的 `Heap` 内部的 `buddy_allocator` 仍持有指向该已销毁栈帧的指针。随后的所有分配、链表写入（`FreeBlock`）和魔数写入都属于 **Use-After-Return 未定义行为**；在未开启栈覆盖优化时测试偶然通过，但在开启特定优化、栈帧复用或使用 Miri 检测时会立即崩溃或报错，同时每次调用占用高达 640 KiB 栈空间存在栈溢出风险。

**建议**：测试中改为使用 `alloc::boxed::Box::into_raw(Box::new(...))`（或 `alloc_zeroed` / `static` 独立互斥区）承载后备内存，并在测试结束时显式回收。

### 6.2 【逻辑缺陷】`size <= 4096` 且 `align > 4096` 时的对齐违规风险

在 `Heap::layout_to_allocator` 中，当 `layout.size() <= 4096` 且 `layout.align() > 4096`（例如 `Layout::from_size_align(64, 8192)`）时：
1. 第一分支 `layout.size() > 4096` 为 `false`；
2. 其余 `Slab64Bytes` ~ `Slab2048Bytes` 分支因 `layout.align()` 不满足而全部跳过；
3. 最终落入 `else { HeapAllocator::Slab4096Bytes }`。

然而 `Slab<4096>::allocate` 仅使用 `Layout::from_size_align_unchecked(64 * 4096, 4096)` 向 Buddy 申请 `4096` 字节对齐的 256 KiB 内存块，再切分成 64 个 `4096` 字节块。其中奇数下标块仅保证 `4096` 字节对齐，无法保证 `8192` 或更高对齐要求。

**建议**：将第一分支条件调整为 `if layout.size() > 4096 || layout.align() > 4096`，使超大对齐的小块请求也路由至 `BuddyAllocator` 处理。

### 6.3 【统计缺陷】`total_bytes()` 与 `used_bytes()` 的双重计数

如第 4.1 节推导，一旦任何 Slab 发生过至少一次扩容：
- `total_bytes()` 会同时统计 `Slab` 中的块总字节数与 `buddy_allocator.stats_total_bytes()`，导致返回的总字节数**大于实际管理的物理内存大小**，且随 Slab 扩容持续膨胀；
- `used_bytes()` 会同时统计 `Slab` 的已用块字节数与包含整块 Slab 配额的 `buddy_allocator.stats_alloc_actual()`，导致**尚未分配给用户的 Slab 空闲块也被重复计入已用字节**。

**建议**：
- `total_bytes()` 应直接返回 `self.buddy_allocator.stats_total_bytes()`；
- `used_bytes()` 应扣除各 Slab 向 Buddy 申请的总容量后再加回各 Slab 实际已借出的块字节数，即：
  `buddy.stats_alloc_actual() - sum(slab_k.total_blocks * k) + sum(slab_k.used_blocks * k)`（等价于 `buddy.stats_alloc_actual() - sum(slab_k.free_blocks * k)`）。

### 6.4 【容量门槛】最小堆大小与 Slab 扩容粒度不匹配

- `MIN_HEAP_SIZE = 0x8000`（32 KiB）仅能满足 `Slab<64>`（4 KiB）、`Slab<128>`（8 KiB）、`Slab<256>`（16 KiB）和 `Slab<512>`（32 KiB）的单次扩容。
- 若一个恰好按 `MIN_HEAP_SIZE` 初始化的 32 KiB 堆尝试分配 `513` 字节（进入 `Slab<1024>`，单次需 64 KiB）、`1025` 字节（需 128 KiB）或 `2049` 字节（需 256 KiB），即便堆内完全空余也会直接 OOM。
- 同时由于 Slab 不会向 Buddy 归还空闲批次，在先大量分配小对象后全部释放、再分配大对象的场景下，内存会被永久锁死在对应档位的 `FreeBlockList` 中。

### 6.5 【代码清理与杂项】

- **过时与不准确注释**：`Cargo.toml` 描述与 `src/lib.rs` 部分注释仍将大块后端写为 `linked list allocator`、将堆描述为 `fixed size heap`、将 `Buddy` 分配写为 `O(n)`、将 `deallocate` 描述为按地址查找 Slab（实际按 `layout` 路由）。（已在本轮同步修正源码 Rustdoc 注释，`Cargo.toml` `description` 字段保留待后续版本发布时统一更新。）
- **死代码**：`Heap::_grow` 为私有未使用方法（依靠下划线前缀抑制未使用警告），其中 `mem_start_addr` 注释亦沿用旧的 `"linked list allocator"` 说法；`FreeBlockList::is_empty` 同样通过 `#[allow(dead_code)]` 保留。
- **`usable_size` 精度差异**：对于 `> 4096` 字节请求，`usable_size` 返回 `(layout.size(), layout.size())`，但 `buddy_system_allocator` 内部实际分配的是 `max(layout.size().next_power_of_two(), max(layout.align(), size_of::<usize>()))` 字节。
- **`AllocError` Trait 缺失**：当前 `AllocError` 仅派生了 `Copy, Clone, PartialEq, Eq, Debug`，未实现 `core::fmt::Display` 或 `core::error::Error`（在 Rust `1.81+` `core::error::Error` 已稳定）。
- **Clippy 提示**：在较新 Rust 工具链（如 `rustc 1.99.0`）下运行 `cargo clippy` 会提示 `manual_is_multiple_of`（`src/lib.rs` 中多处 `% 4096 == 0` / `% MIN_HEAP_SIZE == 0`）、`manual_inspect`（`src/slab.rs` `FreeBlockList::pop` 中的 `.take().map(...)`）及测试代码中的 `let_and_return`、`clone_on_copy`。
