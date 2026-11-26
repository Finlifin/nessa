# 内存管理 (Memory Management)

Nessa 在 Unix（Linux / macOS）上采用 MMTk 0.32 分代回收器 **`StickyImmix`**（默认，支持通过 `NESSA_GC_PLAN=immix` 回退至非分代 `Immix`）+ 大对象空间（LOS），在 Windows（Windows 10 1709+）上采用原生精确 Stop-The-World Mark-Sweep + Immix 风格 32 KiB 块/256 B 行 bump-pointer 分配器 + LOS（`win_gc.rs`），并结合分段式 `Task Stack Pool` 管理任务与定界延续栈段。

> **说明**：早期设计文档曾规划接入实验性的 `LXR` 并发回收器与每 Task 独立分配器；**当前实际运行实现**为**每 OS Worker 线程绑定独立 Mutator**（Unix 下为 `mmtk::Mutator<NessaVM>`，Windows 下为 `WinMutator`，同一 Worker 上顺序切换的多个 Task 共享该线程的 bump-pointer 缓冲区，无需跨线程加锁；LXR 与并发标记仍属远期演进方向）。

## 设计概览

```
┌────────────────── Memory Subsystem ─────────────────────────────────┐
│                                                                      │
│  ┌────────────────────────────────────────────────────────────────┐ │
│  │ Managed Heap Backend (`engine/gc`)                              │ │
│  │                                                                 │ │
│  │  ┌──────────────────┐  ┌──────────────────┐  ┌───────────────┐ │ │
│  │  │ Inline Bump Alloc│  │ Collector Plan   │  │ Lock-free STW │ │ │
│  │  │ (Heap & Tier-1   │  │ (Unix StickyImmix│  │ & Parallel    │ │ │
│  │  │  JIT; Win 32KiB  │  │  / Immix + LOS;  │  │ Chunked Roots │ │ │
│  │  │  block/line bump)│  │  Win Mark-Sweep) │  │ & GcStats     │ │ │
│  │  └──────────────────┘  └──────────────────┘  └───────────────┘ │ │
│  └────────────────────────────────────────────────────────────────┘ │
│                                                                      │
│  ┌────────────────────────────────────────────────────────────────┐ │
│  │ Task Stack Pool (Segmented List)                                │ │
│  │   mmap / VirtualAlloc 8MB slots, guard pages, demand-paged      │ │
│  └────────────────────────────────────────────────────────────────┘ │
│                                                                      │
│  ┌────────────────────────────────────────────────────────────────┐ │
│  │ ExternalRc & Extern Object Table                                │ │
│  │   堆外原子引用计数缓冲（大 String/Bytes）与 FFI 外部对象扩展      │ │
│  └────────────────────────────────────────────────────────────────┘ │
│                                                                      │
└──────────────────────────────────────────────────────────────────────┘
```

## 分配路径

### 快速路径 (Hot Path)

Unix 与 Windows 均暴露 `#[repr(C)] [cursor: usize, limit: usize]` 布局的 `Heap::bump_pointer_ptr()` 与 `Heap::stripe_cursor_ptr()`：

1. **Rust `Heap::alloc_small_raw`（`<= 8 KiB`）**：直接对本地 `BumpPointer { cursor, limit }` 做溢出安全的指针递增，跳过跨 crate 通用分配包装与重复清零（MMTk `Immix`/`StickyImmix` 与 Windows 清理块均已预清零），并为全覆写调用方提供 `alloc_*_uninit` 变体。
2. **Tier-1 JIT 内联分配（`NewObject`）**：对小体积 `Struct`/`Tuple`/`Newtype`（`<= 8 KiB`）直接生成 x86_64 内联 bump-pointer 快路径，写入 16 B `ObjectHeader`（含预计算的 `ScanKind` 与 `stripe`）并初始化字段为 `TAG_UNIT`；块耗尽或无 bump 指针时回退到冷路径 `helper_alloc_object_fast`。
3. **块耗尽与行复用**：慢路径在 Unix 委托给 `mmtk::memory_manager::alloc` 保留 Immix 行洞复用与溢出块机制；在 Windows 优先从 `reusable_blocks` 回收未标记行区间，其次从 `clean_blocks` 或 `alloc_zeroed` 获取新 32 KiB 块。

### 大对象分配

超过阈值（`> 8 KiB`）的常规对象与超出 `u16::MAX` 槽位的含引用对象（`PayloadRole::LargeTagged`，前置 8 B `u64` 字数，上限 `67,108,864` words）进入大对象空间（LOS）；超过 `8,168 B` 的大 `String`/`Bytes` 使用 `PayloadRole::ExternalRc`（Immix 3-word 薄壳 + 堆外原子引用计数缓冲 + STW `WeakObject` 清扫与外部压力记账，上限 `1 GiB`）。

详见 [large-object-management.md](large-object-management.md)。

## GC 策略与动态堆配置

- **Unix 默认 (`StickyImmix` + `LOS`)**：基于 Immix 块/行结构的粘性分代回收器。大多数回收为仅扫描新生代与记忆集的 Nursery GC，必要时触发全堆 Exhaustive GC 与碎片整理（defrag）。`LOCAL_FORWARDING_BITS_SPEC` 融合在 `ObjectHeader::hash_or_fwd` 低 2 bit 中，实现单原子转发写入。
- **Unix 回退 (`Immix` + `LOS`)**：可通过 `NESSA_GC_PLAN=immix` 或 `GcConfig { plan: GcPlan::Immix, .. }` 选择；禁用写屏障时 JIT 与解释器均为零屏障开销。
- **动态堆大小**：`GcConfig::default()` 的 `heap_size == 0` 启用 MMTk `DynamicHeapSize(64 MiB..=1024 MiB)`（`MemBalancerTrigger`）；设置 `heap_size > 0` 或 `NESSA_HEAP_SIZE_MB` 时使用固定堆，也可通过 `NESSA_HEAP_MIN_MB` / `NESSA_HEAP_MAX_MB` 调整动态上下界。`NESSA_GC_THREADS`（默认 `0` 自动取 `available_parallelism().clamp(1, 8)`）控制 GC 并行线程数。
- **Windows (`win_gc` Mark-Sweep + 32 KiB 块/行 bump 分配器 + `LOS`)**：零外部 C++ 运行时依赖，提供与 Unix 一致的 `Heap` API、`WinBumpPointer` ABI、`ScanKind` 跳过及多 Worker STW 协同。
- **远期演进方向（未启用）**：并发标记或 `LXR` 低延迟回收器留待未来按需评估。

## 分代写屏障 (`SideLogBitLayout`)

在 `StickyImmix` 启用时，MMTk 使用全局侧表记录对象的 unlogged 位（`1` = 老年代未记录，`0` = 新生代或已记录），并通过 `gc::side_log_bit_layout()` 向运行时与 JIT 公开查表参数：

```
byte_addr = base_addr + (obj_payload >> (log_bytes_in_region + 3))
bit_shift = (obj_payload >> log_bytes_in_region) & 7
is_unlogged = ((*(byte_addr as *const u8) >> bit_shift) & 1) == unlogged_bit_value
```

- **解释器 / 运行时**：通过 `Heap::write_barrier_post`（单槽写后）、`Heap::write_barrier_object`（批量/容器/LOS 初始化）覆盖所有托管堆槽位写入（`fields`、`collections`、`maps`、`bytes_obj`、`tuples`、`enums` 等），内联过滤立即数/null 与已记录对象，仅在未记录老年代对象上进入冷路径。
- **Tier-1 JIT**：在 `StoreField` 与 `LIST_SET` 上内联发射侧表位测试 + 冷路径 `helper_write_barrier_slow`；对纯立即数 `FieldStoreFastKind` 静态消除屏障；当 `!side_log_bit.enabled`（`Immix` 或 Windows）时不发射任何屏障指令。

## 紧凑槽位与 `ScanKind` 追踪

- **8 字节 `NessaSlot`**：`#[repr(transparent)] struct NessaSlot(Address)`（从 16 B 缩减至 8 B），仅在根枚举阶段用低位 bit 0 区分 pinning root；对象扫描直接过滤非堆立即数 `(raw & 0b111) == 0 && raw != 0`。
- **`ScanKind`（`gc_meta` bits `28..=30`）**：对象分配时标注扫描模式，减少无效槽位遍历：
  - `AllTagged`：常规全槽扫描
  - `Leaf`：跳过扫描（`Future`、`ExternalRc` 壳，以及全部字段严格为非堆立即数的 `Struct`/`Tuple`/`Newtype`；`i64`/`u64`/`isize`/`usize`/`f64`/`f32`/`i128`/`u128` 因可能装箱而始终保留扫描）
  - `SkipFirstWord`：`Enum` 载荷（跳过字 0 判别标签）
  - `MapBuffer`：4-word bucket 仅扫描 key/value 槽
  - `Slot2Only`：`List`/`Map` 包装与 `ErrorEnvelope`（仅扫描槽 2）
  - `Slot3Only`：`Bytes` 包装（仅扫描槽 3）

## Safe-Point、无锁 STW 与并行根扫描

- **无锁 Mutator 握手 (`mutators.rs`)**：每个 mutator 持有独立 `Arc<MutatorSlot>`，通过 Dekker `SeqCst` 握手使 `begin_operation` / `begin_execution` / `Drop(MutatorSession)` 与 `can_initiate_gc_slot` 在常态路径完全无锁；拆分 `collector_cv` 与 `mutators_cv` 消除唤醒惊群。
- **Safe-Point 顺序**：`Heap::safe_point()` 先检查松弛原子 `external_rc::is_gc_needed()` 再检查 `mutators::can_initiate_gc_slot()`，在 `StickyImmix` 下外部内存压力触发 Exhaustive GC 以回收老年代 `ExternalRc` 壳。
- **分块并行根扫描 (`roots.rs`)**：根源表采用 `RwLock`，多根源时为每个根源派发并行 `ScanOneRootSource` 工作包并按 `<= 4096` 槽分块提交；同时支持 `StackContext` 按活动帧 `register_count` 收缩扫描、`SyncRegistry`/`PromiseTable` 原子计数快速跳过空分片，以及 `ConstantPool` 分代成熟水位在 Nursery GC 时跳过已成熟常量。
- **Tier-2 JIT Safepoint**：冷路径 safepoint stub 仅对 `resume_pc` 处活跃的寄存器与槽位执行装箱与重载。

## GC 遥测 (`GcStats`)

`engine/gc/src/stats.rs` 提供分片扫描计数、批量小对象字节记账、Minor/Major 回收次数与停顿分布（p50 / p95 / p99 / max ns）。其中 `bytes_allocated_small` 仅统计 Rust 侧小对象分配（Tier-1 JIT 内联 bump-pointer 快路径为避免热路径开销不更新该计数器，`heap_used_bytes` / `heap_total_bytes` 反映完整的 MMTk 堆用量）。可通过 `gc::gc_stats()` 读取快照，或在运行时设置 `NESSA_GC_STATS_JSON=<path>` 在进程退出前导出完整 JSON 报告。

## Task Stack Pool

详见 [architecture.md](../architecture.md) 5.3 节。

slot 的分配单位是栈段。一个 task 的根栈、每个可捕获 delimiter 的栈和显式克隆的 continuation 分支分别拥有独立 slot。捕获与恢复仅修改栈段链接，不复制帧；普通 in-place handler 不因效应调用额外分配栈。

每个 slot 由运行时所有权对象持有，delimiter 完成、continuation 丢弃、task 取消或销毁时归还。GC 必须扫描活动、父调用者及暂停的 continuation 栈段，包括寄存器、保存的寄存器和闭包环境。详见 [continuation ABI](../continuation-stack-abi.md)。

核心结构：

```
StackPool {
    segments: Vec<Segment>,   // 分段列表
    free_list: Vec<SlotId>,   // 空闲 slot 队列
}

Segment {
    base: *mut u8,            // mmap 基地址
    slot_count: usize,        // 该段的 slot 数量
}

增长规则:
  初始 segment: 64 slots (64 × 8MB = 512MB 虚拟地址空间)
  后续 segment: 容量翻倍 (128 → 256 → ...)
  新 segment 独立 mmap，不要求与前一段虚拟地址连续
```

## 当前边界与未完成项

- 普通托管根均支持移动式槽位写回；无法由宿主更新的 native 副本仅在其 builtin 生命周期内短暂 pin。
- 通用 HostRoot / shadow API、原生栈 SP/FP 切换（见 [continuation ABI](../continuation-stack-abi.md)）以及并发标记 / `LXR` 回收器尚未实现。

## 详细文档

- [large-object-management.md](large-object-management.md) — 大对象分配与管理
- [extern-object-management.md](extern-object-management.md) — FFI 外部对象的生命周期管理
