# ax_slab_allocator 优化日志

本文档按时间顺序记录 `ax_slab_allocator` 的性能优化与修复变更，包含问题根源、实现内容与基准测试前后对比数据。最新完整架构说明与基准快照请分别参阅 [architecture.md](architecture.md) 与 [benchmark.md](benchmark.md)。

---

## 1. 分级扩容粒度与自动减半降级回退（2026-12-20）

### 1.1 问题根源

优化前 `src/lib.rs` 中所有 7 个档位统一使用写死的 `const SET_SIZE: usize = 64;`：

- `Slab<4096>` 单次扩容就向 Buddy 批发 `64 × 4096 B = 256 KiB`，7 档各分配 1 块即可锁死 `508 KiB` 内存；
- **表 3.2（紧缺堆 7 档覆盖）**：`32 KiB`（`3/7`）、`64 KiB`（`4/7`）、`256 KiB`（`6/7`）堆均提前 OOM；
- **表 4（连续内核分配至 OOM 利用率）**：`1 MiB` 堆仅分配到 `80.51%`（有效请求 `59.55%`）即因无法凑齐整批而 OOM；
- **表 1（尾延迟）**：`cold_kernel_steady` / `ax_slab` / `alloc` 的 `Max` 扩容毛刺高达 `17583 ns`。

### 1.2 实现内容

涉及文件：[src/lib.rs](../src/lib.rs)、[src/slab.rs](../src/slab.rs)、[src/tests.rs](../src/tests.rs)。

#### （1）按档位分级设置 `REFILL_BLOCKS`（`src/lib.rs`、`src/slab.rs`）

移除全局常量 `SET_SIZE = 64`，将 `Slab<const BLK_SIZE: usize>` 参数化为 `Slab<const BLK_SIZE: usize, const REFILL_BLOCKS: usize>`，并在 `Slab::new` / `Slab::refill` 中加入编译期 `const { assert!(...) }` 校验（要求 `BLK_SIZE`、`REFILL_BLOCKS` 均为合法 2 的幂且乘积不溢出）。

| 档位 | `BLK_SIZE` | `REFILL_BLOCKS` | 默认扩容批量 | 优化前（`SET_SIZE = 64`） |
| --- | ---: | ---: | ---: | ---: |
| `slab_64_bytes` | 64 B | 64 | 4 KiB | 4 KiB |
| `slab_128_bytes` | 128 B | 32 | 4 KiB | 8 KiB |
| `slab_256_bytes` | 256 B | 16 | 4 KiB | 16 KiB |
| `slab_512_bytes` | 512 B | 8 | 4 KiB | 32 KiB |
| `slab_1024_bytes` | 1024 B | 4 | 4 KiB | 64 KiB |
| `slab_2048_bytes` | 2048 B | 2 | 4 KiB | 128 KiB |
| `slab_4096_bytes` | 4096 B | 2 | 8 KiB | 256 KiB |
| **7 档合计** | — | — | **32 KiB** | **508 KiB** |

- 7 档冷启动总需求 `6 × 4 KiB + 8 KiB = 32 KiB == MIN_HEAP_SIZE`，保证任意档位申请顺序在 `32 KiB` 最小堆下都能 `7/7` 全通过；
- 各分配 1 块后滞留在空闲链表中的最坏空间上限从约 `500 KiB`（`508 KiB - 8128 B`）降至约 `24 KiB`（`32 KiB - 8128 B`）。

#### （2）自动减半降级回退（`src/slab.rs`）

保持 `Slab::allocate` 快路径精简（仅 `self.free_block_list.pop()`），将扩容慢路径抽离至 `#[cold] #[inline(never)] fn refill`：

- 从 `blocks = REFILL_BLOCKS` 开始向 Buddy 申请 `chunk_size = blocks * BLK_SIZE`；失败时执行 `blocks >>= 1` 自动减半重试，最低退至单块 `blocks == 1`（`BLK_SIZE`）；
- 对齐参数使用 `align = chunk_size.min(4096)`：
  - `chunk_size >= 4096` 时维持页对齐 `4096`；
  - `chunk_size < 4096` 时下调至 `chunk_size`（仍是 `>= BLK_SIZE` 的 2 的幂），避免 Buddy 按 `max(size, align)` 把小批次请求重新向上取整回 `4096 B`，防止回退失效以及 `buddy.stats_alloc_actual()` 大于 `chunk_size` 破坏 `used_bytes()` 统计精度；
- 当 `blocks == 1` 时直接返回首地址，省去无意义的 `grow` 与 `pop`。

#### （3）`Slab::grow` 单遍头插优化（`src/slab.rs`）

移除临时 `FreeBlockList` 的两遍构建与搬运，改为按 `i in 0..num_of_blocks` 直接单遍头插至 `self.free_block_list`。在保持原有 LIFO 地址顺序（最高地址块位于链表头）的同时，每个块只写入一次链表指针。

#### （4）单元测试补充（`src/tests.rs`）

新增 3 个针对性单元测试（总数从 `11` 增至 `14`）：

- `tight_32k_heap_all_seven_tiers`：验证 `32 KiB` 堆在升序与降序下均能 `7/7` 通过、无重叠、哨兵值完好且 `used_bytes() == 8128`；
- `slab_4096_refill_fallback_on_tight_heap`：构造 Buddy 仅剩 `4 KiB` 的紧缺场景，验证 `Slab<4096, 2>` 从 `8 KiB` 降级回退至单块 `4 KiB` 成功，耗尽后返回 `Err(AllocError)` 且释放后统计归零；
- `slab_halving_fallback_down_to_single_block`：直接向 `Slab<64, 64>` 依次供给 `2048 B`、`512 B`、`64 B` 内存，验证多级减半回退直至单块以及最终 OOM，全程校验 `buddy.stats_alloc_actual() - slab.free_blocks() * 64` 精确等于存活字节数。

### 1.3 Bench 提升效果

测试环境：`rustc 1.99.0`（`macos-aarch64`，64-bit）。优化前数据取自原 `docs/benchmark.md` 的 `SET_SIZE = 64` 基线快照。

#### （1）表 1：`cold_kernel_steady` / `ax_slab` / `alloc` 尾延迟（ns）

| 指标 | 优化前 | 优化后（无并行编译） | 变化 |
| --- | ---: | ---: | --- |
| `Mean (ns)` | 30.2 | 14.7 | 下降 ~51%（受计时粒度下限影响） |
| `p99.9` | 292 | 83 | 下降 **~3.5x** |
| `Max` | 17583 | 4417 | 下降 **~4.0x** |

#### （2）表 3.2：紧缺堆 7 档覆盖（`64..=4096 B` 升序）

| Heap Size | 优化前（`Tiers / First OOM / Used`） | 优化后（`Tiers / First OOM / Used`） |
| --- | --- | --- |
| 32 KiB | 3/7 / `512 B` / 448 B | **7/7** / `None` / **8128 B** |
| 64 KiB | 4/7 / `1024 B` / 960 B | **7/7** / `None` / **8128 B** |
| 256 KiB | 6/7 / `4096 B` / 4032 B | **7/7** / `None` / **8128 B** |
| 512 KiB | 7/7 / `None` / 8128 B | **7/7** / `None` / **8128 B** |
| 1 MiB | 7/7 / `None` / 8128 B | **7/7** / `None` / **8128 B** |

#### （3）表 4：连续内核分配至 OOM 有效利用率

| Heap Size | 指标 | 优化前 | 优化后 | 变化 | 同场 `buddy` 参考 |
| --- | --- | ---: | ---: | ---: | ---: |
| 1 MiB | Allocs Before OOM | 424 | **561** | +137（+32.3%） | 586 |
| 1 MiB | Effective Util (Req/Total) | 59.55% | **74.45%** | **+14.90 pp** | 75.21% |
| 1 MiB | Allocated Util (Used/Total) | 80.51% | **98.85%** | **+18.34 pp** | 99.62% |
| 4 MiB | Allocs Before OOM | 1970 | **2052** | +82（+4.2%） | 2070 |
| 4 MiB | Effective Util (Req/Total) | 67.37% | **72.64%** | **+5.27 pp** | 73.10% |
| 4 MiB | Allocated Util (Used/Total) | 92.58% | **99.40%** | **+6.82 pp** | 99.80% |

#### （4）Criterion 吞吐与快路径验证

| Criterion 用例 | 优化前（`ax_slab`） | 优化后（`ax_slab`） | 变化 | 同场 `buddy` 参考 |
| --- | ---: | ---: | --- | ---: |
| `slab_warm_single/64`（单次 `alloc + dealloc`） | `1.85 ns`（`539.9 Melem/s`） | **`1.65 ns`**（`604.5 Melem/s`） | 延迟 **-11.9%**（`p < 0.05`） | `41.65 ns`（**~25.2x** 更快） |
| `kernel_steady_churn/no_touch`（20k 步混合流） | `54.99 µs`（`382.3 Melem/s`） | **`54.20 µs`**（`387.9 Melem/s`） | 无回归（`-1.59%`, `p = 0.21`） | `134.49 µs`（**~2.48x** 更快） |

> 注：`slab_warm_single/64` 的 `11.9%` 提升主要受益于将冷路径 `refill` 标记为 `#[cold] #[inline(never)]`，使快路径指令布局更紧凑。

### 1.4 未变项与后续方向

- **表 2（稳态内存效率与内部碎片）**：各负载 `Peak Used` 与 `Avg Used/Req` 与优化前完全一致；
- **表 3.1（阶段切换内存滞留）**：`4 MiB: 64B (60%) -> Free -> 8 KiB` 仍为 `39.84%`，`64..1024B (50%) -> Free -> 64 KiB` 仍为 `48.44%`。这是由于 Slab 空闲块目前永不归还给 Buddy，后续如需改善阶段切换场景，需引入按页/按批次回收机制。
