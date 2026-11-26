//! Native Windows Stop-The-World Precise Immix-Style Block/Line Mark-Sweep + LOS Collector.
//!
//! Provides full API parity with the Unix MMTk backend (including inline `[cursor, limit]`
//! bump-pointer fast-path allocation, `ScanKind` skipping, write-barrier no-ops, telemetry,
//! and STW [`mutators`] / [`roots`] invariants) without requiring POSIX `mmap` overcommit,
//! supporting Windows 10 1709+ and Wine cleanly.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use type_pool::TypeIndex;

use crate::{
    DEFAULT_MAX_HEAP_SIZE, DEFAULT_MIN_HEAP_SIZE, EXTERNAL_RC_SHELL_WORDS, ExternalRcHandle,
    GC_FLAGS, GcConfig, LARGE_TAGGED_PREFIX_BYTES, MAX_LARGE_TAGGED_WORDS, NessaSlot, ObjectHeader,
    PayloadRole, ScanKind, SideLogBitLayout, external_rc, mutators, roots, stats,
    visit_payload_reference_slots,
};

/// Bit 0 of `ObjectHeader::gc_meta` (collector-private mark bit on Windows).
pub(crate) const MARK_BIT: u32 = 0x1;

/// Maximum object size (header + payload) eligible for block bump-pointer allocation.
const LARGE_OBJECT_THRESHOLD: usize = 8192;

/// 32 KiB block aligned to 32 KiB so any interior address maps to its [`WinBlockHeader`] via bitmask.
const BLOCK_SIZE: usize = 32 * 1024;
const BLOCK_MASK: usize = BLOCK_SIZE - 1;
const LINE_SIZE: usize = 256;
const LINES_PER_BLOCK: usize = BLOCK_SIZE / LINE_SIZE; // 128 lines; line 0 stores WinBlockHeader
const FIRST_DATA_LINE: usize = 1;
const MAX_CACHED_CLEAN_BLOCKS: usize = 64; // up to 2 MiB of recycled zeroed blocks
const SMALL_BYTES_FLUSH_THRESHOLD: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Address(usize);

impl Address {
    #[inline]
    pub const fn as_usize(self) -> usize {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OpaquePointer(usize);

impl OpaquePointer {
    pub const UNINITIALIZED: Self = Self(0);

    #[inline]
    pub const fn from_address(addr: usize) -> Self {
        Self(addr)
    }

    #[inline]
    pub const fn to_address(self) -> Address {
        Address(self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VMThread(pub OpaquePointer);

impl VMThread {
    pub const UNINITIALIZED: Self = Self(OpaquePointer::UNINITIALIZED);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VMMutatorThread(pub VMThread);

/// Inline bump-pointer pair matching MMTk's `#[repr(C)] BumpPointer { cursor, limit }`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct WinBumpPointer {
    pub cursor: usize,
    pub limit: usize,
}

const _: () = {
    assert!(std::mem::size_of::<WinBumpPointer>() == 2 * std::mem::size_of::<usize>());
    assert!(std::mem::offset_of!(WinBumpPointer, cursor) == 0);
    assert!(std::mem::offset_of!(WinBumpPointer, limit) == std::mem::size_of::<usize>());
};

/// Header stored in line 0 (first 256 bytes) of every 32 KiB aligned [`WinBlock`].
#[repr(C)]
struct WinBlockHeader {
    /// Per-line mark epoch (`line_marks[i] == current_epoch` means line `i` holds live data).
    line_marks: [u8; LINES_PER_BLOCK],
}

const _: () = {
    assert!(std::mem::size_of::<WinBlockHeader>() <= LINE_SIZE);
};

#[inline]
fn block_layout() -> Layout {
    // SAFETY: `BLOCK_SIZE` (32768) is a non-zero power of two.
    unsafe { Layout::from_size_align_unchecked(BLOCK_SIZE, BLOCK_SIZE) }
}

/// Per-worker mutator state owned by [`Heap`].
///
/// Small objects (`<= 8 KiB`) bump-allocate directly from `bump_pointer` inside 32 KiB
/// Immix-style blocks without locking; large objects (`> 8 KiB` or `LargeTagged`) append
/// to `local_large_objects` and are drained under STW.
pub struct WinMutator {
    bump_pointer: WinBumpPointer,
    /// Reusable block currently being hole-scanned by this mutator, if any.
    reusable_block: usize,
    reusable_next_line: usize,
    /// Large objects (`> LARGE_OBJECT_THRESHOLD` or `LargeTagged`) allocated since last flush.
    local_large_objects: Vec<usize>,
    local_large_bytes: usize,
}

impl WinMutator {
    fn new() -> Self {
        Self {
            bump_pointer: WinBumpPointer::default(),
            reusable_block: 0,
            reusable_next_line: LINES_PER_BLOCK,
            local_large_objects: Vec::with_capacity(16),
            local_large_bytes: 0,
        }
    }

    #[inline]
    fn reset_bump(&mut self) {
        self.bump_pointer = WinBumpPointer::default();
        self.reusable_block = 0;
        self.reusable_next_line = LINES_PER_BLOCK;
    }
}

struct CollectorSharedState {
    /// All currently allocated 32 KiB small-object blocks (base addresses).
    all_blocks: Vec<usize>,
    /// Zeroed, ready-to-use 32 KiB blocks recycled across collections.
    clean_blocks: Vec<usize>,
    /// Partially live blocks containing unmarked free lines for hole allocation.
    reusable_blocks: Vec<usize>,
    /// Line mark epoch incremented on every GC (1..=255, wrapping skips 0).
    line_epoch: u8,
    /// Large objects flushed from destroyed mutators or overflowed buffers.
    flushed_large_objects: Vec<usize>,
    /// Approximate bytes allocated since last collection (blocks + large objects).
    allocated_since_gc: usize,
    /// Dynamic byte threshold triggering background STW collection.
    next_gc_threshold: usize,
    /// Lower bound heap threshold.
    min_threshold: usize,
    /// Upper bound heap cap.
    max_threshold: usize,
    /// Monotonic requested GC ticket counter.
    requested_ticket: u64,
    /// Monotonic completed GC ticket counter.
    completed_ticket: u64,
}

struct WinCollector {
    state: Mutex<CollectorSharedState>,
    worker_cv: Condvar,
    done_cv: Condvar,
    live_bytes_approx: AtomicUsize,
    heap_total_bytes: AtomicUsize,
}

static WIN_COLLECTOR: OnceLock<&'static WinCollector> = OnceLock::new();

fn collector_with_bounds(min_heap: usize, max_heap: usize) -> &'static WinCollector {
    WIN_COLLECTOR.get_or_init(|| {
        let min_threshold = min_heap.max(4 * 1024 * 1024);
        let max_threshold = max_heap.max(min_threshold);
        stats::set_active_plan_name("WinMarkSweep");
        let boxed = Box::new(WinCollector {
            state: Mutex::new(CollectorSharedState {
                all_blocks: Vec::with_capacity(64),
                clean_blocks: Vec::with_capacity(16),
                reusable_blocks: Vec::with_capacity(32),
                line_epoch: 1,
                flushed_large_objects: Vec::with_capacity(64),
                allocated_since_gc: 0,
                next_gc_threshold: min_threshold,
                min_threshold,
                max_threshold,
                requested_ticket: 0,
                completed_ticket: 0,
            }),
            worker_cv: Condvar::new(),
            done_cv: Condvar::new(),
            live_bytes_approx: AtomicUsize::new(0),
            heap_total_bytes: AtomicUsize::new(min_threshold),
        });
        let static_ref: &'static WinCollector = Box::leak(boxed);
        std::thread::Builder::new()
            .name("nessa-gc-worker".to_string())
            .spawn(move || gc_worker_loop(static_ref))
            .expect("failed to spawn Windows GC worker thread");
        static_ref
    })
}

fn collector_default() -> &'static WinCollector {
    collector_with_bounds(DEFAULT_MIN_HEAP_SIZE, DEFAULT_MAX_HEAP_SIZE)
}

pub(crate) fn current_heap_bytes_snapshot() -> (usize, usize) {
    if let Some(col) = WIN_COLLECTOR.get().copied() {
        (
            col.live_bytes_approx.load(Ordering::Relaxed),
            col.heap_total_bytes.load(Ordering::Relaxed),
        )
    } else {
        (0, 0)
    }
}

/// Windows mark-sweep is always full-heap / exhaustive.
#[inline]
pub fn current_gc_is_exhaustive() -> bool {
    true
}

/// Windows mark-sweep does not use a generational side log bit.
pub fn side_log_bit_layout() -> SideLogBitLayout {
    SideLogBitLayout {
        base_addr: 0,
        log_bytes_in_region: 3,
        unlogged_bit_value: 1,
        enabled: false,
    }
}

#[inline]
fn is_small_block_object(header: &ObjectHeader) -> bool {
    header.payload_role() != Some(PayloadRole::LargeTagged)
        && header.object_size() <= LARGE_OBJECT_THRESHOLD
}

fn gc_worker_loop(col: &'static WinCollector) {
    let mut tracked_large: Vec<usize> = Vec::with_capacity(256);
    let mut mark_stack: Vec<usize> = Vec::with_capacity(2048);
    let mut marked_objects: Vec<usize> = Vec::with_capacity(4096);

    loop {
        let target_ticket = {
            let mut guard = col.state.lock().unwrap();
            while guard.completed_ticket >= guard.requested_ticket {
                guard = col.worker_cv.wait(guard).unwrap();
            }
            guard.requested_ticket
        };

        let stw_start = Instant::now();

        // 1. Stop all active mutator operations across all VM worker threads.
        let stopped_mutators = mutators::stop_all();

        // 2. Drain flushed large objects, reset mutator bump buffers, and advance line mark epoch.
        let line_epoch = {
            let mut guard = col.state.lock().unwrap();
            tracked_large.append(&mut guard.flushed_large_objects);
            guard.allocated_since_gc = 0;
            guard.reusable_blocks.clear();
            guard.line_epoch = guard.line_epoch.wrapping_add(1);
            if guard.line_epoch == 0 {
                // Wrapped around u8: clear stale marks across all live blocks.
                for &base in &guard.all_blocks {
                    // SAFETY: `base` is an aligned allocated `WinBlockHeader`.
                    unsafe {
                        (*(base as *mut WinBlockHeader)).line_marks = [0; LINES_PER_BLOCK];
                    }
                }
                guard.line_epoch = 1;
            }
            guard.line_epoch
        };

        for mutator_ptr in stopped_mutators {
            // SAFETY: `mutators::stop_all()` guarantees exclusive access to all registered
            // `WinMutator` instances until `mutators::resume()`.
            let m = unsafe { &mut *mutator_ptr };
            m.reset_bump();
            tracked_large.append(&mut m.local_large_objects);
            m.local_large_bytes = 0;
        }

        // 3. Prepare conditional / weak roots under STW.
        // SAFETY: All mutators are stopped for the entire collection epoch.
        unsafe {
            roots::prepare_conditional_roots();
            external_rc::prepare_stw();
        };

        // 4. Mark from VM root slots.
        mark_stack.clear();
        marked_objects.clear();
        let root_start = Instant::now();
        // SAFETY: All mutators are stopped; root slots hold aligned `TaggedValue` words.
        unsafe {
            roots::scan_roots(&mut |slot| {
                if let Some(payload_addr) = slot.untagged().load_payload_addr() {
                    mark_object(
                        payload_addr,
                        line_epoch,
                        &mut mark_stack,
                        &mut marked_objects,
                    );
                }
            });
        }
        stats::add_root_scan_ns(root_start.elapsed().as_nanos() as u64);
        drain_mark_stack(line_epoch, &mut mark_stack, &mut marked_objects);

        // 5. Fixed-point conditional root tracing, followed by weak sweep and forward.
        let weak_start = Instant::now();
        loop {
            // SAFETY: Called under STW after transitive mark closure drained.
            unsafe {
                external_rc::trace_stw();
            }
            let exposed_new = if roots::has_conditional_roots() {
                unsafe {
                    roots::trace_conditional_roots(&mut |slot| {
                        if let Some(payload_addr) = slot.untagged().load_payload_addr() {
                            mark_object(
                                payload_addr,
                                line_epoch,
                                &mut mark_stack,
                                &mut marked_objects,
                            );
                        }
                    })
                }
            } else {
                false
            };
            drain_mark_stack(line_epoch, &mut mark_stack, &mut marked_objects);
            if !exposed_new {
                break;
            }
        }
        // SAFETY: Fixed point reached; `WeakObject::is_reachable` reads `MARK_BIT` before clearing.
        unsafe {
            roots::sweep_conditional_roots();
            external_rc::sweep_stw(true);
            external_rc::forward_stw();
            roots::forward_conditional_roots(&mut |_slot| {});
        }
        stats::add_weak_sweep_ns(weak_start.elapsed().as_nanos() as u64);

        // 6. Sweep unmarked large objects, clear `MARK_BIT` on all surviving objects, and sweep blocks.
        let mut surviving_bytes = 0usize;
        let mut write_idx = 0usize;
        for read_idx in 0..tracked_large.len() {
            let payload_addr = tracked_large[read_idx];
            let payload_ptr = payload_addr as *mut u8;
            // SAFETY: Every entry in `tracked_large` was allocated by `Heap` via `alloc_zeroed`.
            unsafe {
                let header = ObjectHeader::from_payload_ptr_mut(payload_ptr);
                let obj_size = header.object_size();
                if (header.gc_meta & MARK_BIT) != 0 {
                    tracked_large[write_idx] = payload_addr;
                    write_idx += 1;
                    surviving_bytes = surviving_bytes.saturating_add(obj_size);
                } else {
                    let block_ptr = payload_ptr.sub(header.header_offset());
                    let layout = Layout::from_size_align_unchecked(obj_size, 8);
                    dealloc(block_ptr, layout);
                }
            }
        }
        tracked_large.truncate(write_idx);

        // Clear `MARK_BIT` on every marked survivor (both small-block and large objects).
        for payload_addr in marked_objects.drain(..) {
            // SAFETY: Every marked address is a live managed object payload.
            unsafe {
                let header = ObjectHeader::from_payload_ptr_mut(payload_addr as *mut u8);
                header.gc_meta &= !MARK_BIT;
            }
        }

        // Sweep 32 KiB small-object blocks: reclaim empty blocks, queue partially live blocks for line reuse.
        let total_heap_bytes = {
            let mut guard = col.state.lock().unwrap();
            let mut retained_blocks = Vec::with_capacity(guard.all_blocks.len());
            let mut dead_blocks = Vec::new();
            let mut reusable = Vec::new();
            let mut live_block_bytes = 0usize;

            for &base in &guard.all_blocks {
                // SAFETY: `base` is a live 32 KiB block with initialized `WinBlockHeader`.
                let hdr = unsafe { &*(base as *const WinBlockHeader) };
                let mut marked_lines = 0usize;
                for &m in &hdr.line_marks[FIRST_DATA_LINE..LINES_PER_BLOCK] {
                    if m == line_epoch {
                        marked_lines += 1;
                    }
                }
                if marked_lines == 0 {
                    dead_blocks.push(base);
                } else {
                    retained_blocks.push(base);
                    live_block_bytes = live_block_bytes.saturating_add(marked_lines * LINE_SIZE);
                    // Blocks with at least 2 free lines can be reused for small-object holes.
                    if marked_lines + 2 <= (LINES_PER_BLOCK - FIRST_DATA_LINE) {
                        reusable.push(base);
                    }
                }
            }

            for base in dead_blocks {
                if guard.clean_blocks.len() < MAX_CACHED_CLEAN_BLOCKS {
                    // SAFETY: Zero dead block once so it is clean for future bump allocation.
                    unsafe {
                        std::ptr::write_bytes(base as *mut u8, 0, BLOCK_SIZE);
                    }
                    guard.clean_blocks.push(base);
                } else {
                    // SAFETY: `base` was allocated with `block_layout()`.
                    unsafe {
                        dealloc(base as *mut u8, block_layout());
                    }
                }
            }

            surviving_bytes = surviving_bytes.saturating_add(live_block_bytes);
            guard.all_blocks = retained_blocks;
            guard.reusable_blocks = reusable;
            guard.next_gc_threshold = surviving_bytes
                .saturating_mul(2)
                .clamp(guard.min_threshold, guard.max_threshold);
            guard.completed_ticket = target_ticket;
            guard.next_gc_threshold
        };

        // 7. Record telemetry, resume mutators, and notify waiters.
        col.live_bytes_approx
            .store(surviving_bytes, Ordering::Release);
        col.heap_total_bytes
            .store(total_heap_bytes, Ordering::Release);
        stats::record_gc_cycle(
            true,
            stw_start.elapsed().as_nanos() as u64,
            surviving_bytes,
            total_heap_bytes,
        );
        mutators::resume();
        col.done_cv.notify_all();
    }
}

#[inline]
fn mark_object(
    payload_addr: usize,
    line_epoch: u8,
    mark_stack: &mut Vec<usize>,
    marked_objects: &mut Vec<usize>,
) {
    // SAFETY: Root/field slots with `(raw & 0b111) == 0 && raw != 0` point to live managed object payloads.
    let header = unsafe { ObjectHeader::from_payload_ptr_mut(payload_addr as *mut u8) };
    if (header.gc_meta & MARK_BIT) == 0 {
        header.gc_meta |= MARK_BIT;
        marked_objects.push(payload_addr);
        if is_small_block_object(header) {
            let obj_start = payload_addr - header.header_offset();
            let obj_end = obj_start + header.object_size();
            let block_base = obj_start & !BLOCK_MASK;
            let start_line = (obj_start - block_base) / LINE_SIZE;
            let end_line = (obj_end - 1 - block_base) / LINE_SIZE;
            // SAFETY: Small objects live strictly within `[block_base + LINE_SIZE, block_base + BLOCK_SIZE)`.
            let block_hdr = unsafe { &mut *(block_base as *mut WinBlockHeader) };
            for line in start_line..=end_line.min(LINES_PER_BLOCK - 1) {
                block_hdr.line_marks[line] = line_epoch;
            }
        }
        mark_stack.push(payload_addr);
    }
}

fn drain_mark_stack(line_epoch: u8, mark_stack: &mut Vec<usize>, marked_objects: &mut Vec<usize>) {
    while let Some(payload_addr) = mark_stack.pop() {
        // SAFETY: `payload_addr` was marked from a live managed allocation with valid `ObjectHeader`.
        let header = unsafe { ObjectHeader::from_payload_ptr(payload_addr as *const u8) };
        let leaf_skipped = visit_payload_reference_slots(payload_addr, header, |slot_addr| {
            // SAFETY: `slot_addr` is an aligned 8-byte `TaggedValue` field inside the live payload.
            let raw = unsafe { *(slot_addr as *const usize) };
            if (raw & 0b111) == 0 && raw != 0 {
                mark_object(raw, line_epoch, mark_stack, marked_objects);
            }
        });
        if leaf_skipped {
            stats::record_object_leaf_skipped(0);
        } else {
            stats::record_object_scanned(0);
        }
    }
}

impl NessaSlot {
    #[inline]
    pub(crate) fn load_payload_addr(&self) -> Option<usize> {
        // SAFETY: `self.0` addresses an aligned, initialized `u64`/`usize` slot under STW.
        let raw = unsafe { *(self.0 as *const usize) };
        if (raw & 0b111) == 0 && raw != 0 {
            Some(raw)
        } else {
            None
        }
    }
}

pub struct NessaActivePlan;

impl NessaActivePlan {
    pub fn is_mutator(tls: VMThread) -> bool {
        mutators::contains(tls)
    }
}

pub struct Heap {
    pub(crate) mutator: Box<WinMutator>,
    pub(crate) tls: VMMutatorThread,
    mutator_slot: Arc<mutators::MutatorSlot>,
    stripe_cursor: u32,
    alloc_count: AtomicUsize,
    local_small_bytes: u64,
    _tls_identity: Box<u8>,
}

// SAFETY: Moving `Heap` transfers exclusive ownership of its `Box<WinMutator>` and TLS token
// without changing their heap addresses; collector access is gated by the STW barrier.
unsafe impl Send for Heap {}

impl Heap {
    pub fn completed_collections(&self) -> u64 {
        mutators::completed_collections()
    }

    /// Pointer to this heap's inline `[cursor, limit]` bump-pointer pair for JIT fast-path allocation.
    #[inline(always)]
    pub fn bump_pointer_ptr(&self) -> *mut usize {
        (&self.mutator.bump_pointer as *const WinBumpPointer)
            .cast_mut()
            .cast::<usize>()
    }

    /// Pointer to this heap's mutable `stripe_cursor` (`u32`) for JIT inline header construction.
    #[inline(always)]
    pub fn stripe_cursor_ptr(&mut self) -> *mut u32 {
        &mut self.stripe_cursor as *mut u32
    }

    #[inline(always)]
    fn next_stripe(&mut self) -> u32 {
        let s = self.stripe_cursor;
        self.stripe_cursor = s.wrapping_add(1);
        s & 0x3F
    }

    #[inline(always)]
    fn record_small_alloc_bytes(&mut self, total_size: usize) {
        self.local_small_bytes = self.local_small_bytes.wrapping_add(total_size as u64);
        if self.local_small_bytes >= SMALL_BYTES_FLUSH_THRESHOLD {
            self.flush_local_bytes();
        }
    }

    #[cold]
    fn flush_local_bytes(&mut self) {
        if self.local_small_bytes != 0 {
            stats::add_bytes_allocated_small(self.local_small_bytes);
            self.local_small_bytes = 0;
        }
    }

    /// # Safety
    /// Hold a mutator operation with all live references published to roots.
    pub unsafe fn collect_garbage(&self) -> bool {
        let col = collector_default();
        {
            let mut guard = col.state.lock().unwrap();
            guard.requested_ticket += 1;
            GC_FLAGS.gc_requested.store(true, Ordering::Release);
            col.worker_cv.notify_one();
        }
        mutators::block(self.tls);
        true
    }

    /// # Safety
    /// Heap must outlive the returned guard and calls for one Heap must be exclusive to the thread.
    #[inline]
    pub unsafe fn begin_operation(&self) -> mutators::MutatorSession<'static> {
        mutators::begin_slot(&self.mutator_slot)
    }

    /// # Safety
    /// Same requirements as `begin_operation`.
    #[inline]
    pub unsafe fn begin_execution(
        &self,
    ) -> Result<mutators::MutatorSession<'static>, mutators::MutatorAccessError> {
        mutators::begin_execution_slot(&self.mutator_slot)
    }

    #[inline(always)]
    fn alloc_small_raw(&mut self, total_size: usize) -> usize {
        debug_assert!(total_size >= ObjectHeader::SIZE);
        debug_assert!(total_size <= LARGE_OBJECT_THRESHOLD);
        debug_assert_eq!(total_size & 7, 0);

        let bp = &mut self.mutator.bump_pointer;
        let cursor = bp.cursor;
        let new_cursor = cursor.wrapping_add(total_size);
        if new_cursor <= bp.limit && new_cursor > cursor {
            bp.cursor = new_cursor;
            return cursor;
        }
        self.alloc_small_slow(total_size)
    }

    #[cold]
    fn alloc_small_slow(&mut self, total_size: usize) -> usize {
        self.flush_local_bytes();
        let col = collector_default();

        // 1. Try hole-recycling inside current or pooled reusable blocks for sub-block objects.
        if total_size <= LINE_SIZE * 4 && self.acquire_reusable_lines(col, total_size) {
            let bp = &mut self.mutator.bump_pointer;
            let cursor = bp.cursor;
            bp.cursor = cursor + total_size;
            return cursor;
        }

        // 2. Acquire a clean 32 KiB zeroed block (checking GC threshold).
        loop {
            let trigger_gc = {
                let mut guard = col.state.lock().unwrap();
                let live_approx = col.live_bytes_approx.load(Ordering::Relaxed);
                if live_approx.saturating_add(guard.allocated_since_gc) >= guard.next_gc_threshold
                    && guard.requested_ticket == guard.completed_ticket
                {
                    guard.requested_ticket += 1;
                    GC_FLAGS.gc_requested.store(true, Ordering::Release);
                    col.worker_cv.notify_one();
                    true
                } else {
                    false
                }
            };
            if trigger_gc {
                mutators::block(self.tls);
                continue;
            }

            let block_base = {
                let mut guard = col.state.lock().unwrap();
                let base = if let Some(cached) = guard.clean_blocks.pop() {
                    cached
                } else {
                    // SAFETY: `block_layout()` is 32 KiB aligned to 32 KiB.
                    let raw = unsafe { alloc_zeroed(block_layout()) };
                    if raw.is_null() {
                        return 0;
                    }
                    raw as usize
                };
                guard.all_blocks.push(base);
                guard.allocated_since_gc = guard.allocated_since_gc.saturating_add(BLOCK_SIZE);
                base
            };

            let start = block_base + FIRST_DATA_LINE * LINE_SIZE;
            let limit = block_base + BLOCK_SIZE;
            self.mutator.bump_pointer = WinBumpPointer {
                cursor: start + total_size,
                limit,
            };
            return start;
        }
    }

    fn acquire_reusable_lines(&mut self, col: &'static WinCollector, min_bytes: usize) -> bool {
        let min_lines = min_bytes.div_ceil(LINE_SIZE);
        loop {
            if self.mutator.reusable_block == 0 {
                let mut guard = col.state.lock().unwrap();
                if let Some(block) = guard.reusable_blocks.pop() {
                    self.mutator.reusable_block = block;
                    self.mutator.reusable_next_line = FIRST_DATA_LINE;
                } else {
                    return false;
                }
            }

            let base = self.mutator.reusable_block;
            let line_epoch = col.state.lock().unwrap().line_epoch;
            // SAFETY: `base` is an allocated block whose `line_marks` are immutable between GCs.
            let hdr = unsafe { &*(base as *const WinBlockHeader) };
            let mut idx = self.mutator.reusable_next_line;

            while idx < LINES_PER_BLOCK {
                // Skip marked lines.
                while idx < LINES_PER_BLOCK && hdr.line_marks[idx] == line_epoch {
                    idx += 1;
                }
                let start_line = idx;
                while idx < LINES_PER_BLOCK && hdr.line_marks[idx] != line_epoch {
                    idx += 1;
                }
                let run_len = idx - start_line;
                if run_len >= min_lines {
                    let cursor = base + start_line * LINE_SIZE;
                    let limit = base + idx * LINE_SIZE;
                    // SAFETY: Unmarked lines `[start_line..idx)` contain no live objects.
                    unsafe {
                        std::ptr::write_bytes(cursor as *mut u8, 0, limit - cursor);
                    }
                    self.mutator.bump_pointer = WinBumpPointer { cursor, limit };
                    self.mutator.reusable_next_line = idx;
                    if idx >= LINES_PER_BLOCK {
                        self.mutator.reusable_block = 0;
                    }
                    return true;
                }
            }
            self.mutator.reusable_block = 0;
        }
    }

    /// # Safety
    /// Hold a mutator operation and publish/root the returned pointer before the next safepoint.
    #[inline]
    pub unsafe fn alloc_object(
        &mut self,
        type_index: TypeIndex,
        payload_words: u16,
    ) -> Option<NonNull<u8>> {
        // SAFETY: caller upholds mutator session and root publication invariants.
        unsafe {
            self.alloc_with_role_and_scan(
                type_index,
                payload_words,
                PayloadRole::Ordinary,
                ScanKind::AllTagged,
                false,
            )
        }
    }

    /// # Safety
    /// Caller must initialize all scanned payload words before the next allocation or safepoint.
    #[inline]
    pub unsafe fn alloc_object_uninit(
        &mut self,
        type_index: TypeIndex,
        payload_words: u16,
    ) -> Option<NonNull<u8>> {
        // SAFETY: caller upholds mutator/root and initialization invariants.
        unsafe {
            self.alloc_with_role_and_scan(
                type_index,
                payload_words,
                PayloadRole::Ordinary,
                ScanKind::AllTagged,
                true,
            )
        }
    }

    /// # Safety
    /// Caller guarantees `scan_kind` accurately covers every managed pointer slot stored in payload.
    #[inline]
    pub unsafe fn alloc_object_with_scan(
        &mut self,
        type_index: TypeIndex,
        payload_words: u16,
        scan_kind: ScanKind,
    ) -> Option<NonNull<u8>> {
        // SAFETY: caller upholds mutator/root and `scan_kind` invariants.
        unsafe {
            self.alloc_with_role_and_scan(
                type_index,
                payload_words,
                PayloadRole::Ordinary,
                scan_kind,
                false,
            )
        }
    }

    /// # Safety
    /// Caller guarantees `scan_kind` is sound and initializes all scanned payload words before safepoint.
    #[inline]
    pub unsafe fn alloc_object_with_scan_uninit(
        &mut self,
        type_index: TypeIndex,
        payload_words: u16,
        scan_kind: ScanKind,
    ) -> Option<NonNull<u8>> {
        // SAFETY: caller upholds mutator/root, `scan_kind`, and initialization invariants.
        unsafe {
            self.alloc_with_role_and_scan(
                type_index,
                payload_words,
                PayloadRole::Ordinary,
                scan_kind,
                true,
            )
        }
    }

    /// # Safety
    /// Caller must hold a mutator operation, initialize payload words before safepoint, and obey role invariants.
    #[inline]
    pub unsafe fn alloc_with_role_uninit(
        &mut self,
        type_index: TypeIndex,
        payload_words: u16,
        role: PayloadRole,
    ) -> Option<NonNull<u8>> {
        // SAFETY: caller upholds mutator/root, role, and initialization invariants.
        unsafe {
            self.alloc_with_role_and_scan(
                type_index,
                payload_words,
                role,
                ScanKind::AllTagged,
                true,
            )
        }
    }

    unsafe fn alloc_with_role_and_scan(
        &mut self,
        type_index: TypeIndex,
        payload_words: u16,
        role: PayloadRole,
        scan_kind: ScanKind,
        _uninit: bool,
    ) -> Option<NonNull<u8>> {
        let payload_bytes = (payload_words as usize).checked_mul(8)?;
        let stripe = self.next_stripe();
        let mut header =
            ObjectHeader::new_with_stripe_and_scan(type_index, payload_words, stripe, scan_kind);
        header.gc_meta |= (role as u32) << 19;
        // SAFETY: caller upholds mutator/root invariants; header matches `payload_bytes`.
        unsafe { self.alloc_raw_object(header, payload_bytes) }
    }

    /// # Safety
    /// Caller holds a mutator operation and initializes the 3-word Error envelope before safepoint.
    pub unsafe fn alloc_error_envelope(&mut self, type_index: TypeIndex) -> Option<NonNull<u8>> {
        // SAFETY: role is stamped in header prior to publication.
        unsafe {
            self.alloc_with_role_and_scan(
                type_index,
                3,
                PayloadRole::ErrorEnvelope,
                ScanKind::Slot2Only,
                false,
            )
        }
    }

    /// # Safety
    /// Caller holds a mutator operation and publishes the byte buffer before safepoint.
    pub unsafe fn alloc_byte_buffer(
        &mut self,
        type_index: TypeIndex,
        byte_len: usize,
    ) -> Option<NonNull<u8>> {
        let payload_words = byte_len.checked_add(7)? / 8;
        let header = ObjectHeader::new_byte_buffer(type_index, payload_words)?;
        let payload_bytes = payload_words.checked_mul(8)?;
        // SAFETY: caller upholds mutator/root invariants; header matches `payload_bytes`.
        unsafe { self.alloc_raw_object(header, payload_bytes) }
    }

    /// # Safety
    /// Caller holds a mutator operation and initializes all bytes read before publication.
    pub unsafe fn alloc_byte_buffer_uninit(
        &mut self,
        type_index: TypeIndex,
        byte_len: usize,
    ) -> Option<NonNull<u8>> {
        // SAFETY: caller upholds mutator/root and initialization invariants.
        unsafe { self.alloc_byte_buffer(type_index, byte_len) }
    }

    /// # Safety
    /// Same mutator-operation, initialization, and root-publication obligations as
    /// [`Heap::alloc_object`].
    pub unsafe fn alloc_tagged_words(
        &mut self,
        type_index: TypeIndex,
        payload_words: usize,
    ) -> Option<NonNull<u8>> {
        // SAFETY: caller upholds mutator/root invariants.
        unsafe {
            self.alloc_tagged_words_with_scan(type_index, payload_words, ScanKind::AllTagged, false)
        }
    }

    /// # Safety
    /// Caller must initialize all payload slots before the next allocation or safepoint.
    pub unsafe fn alloc_tagged_words_uninit(
        &mut self,
        type_index: TypeIndex,
        payload_words: usize,
    ) -> Option<NonNull<u8>> {
        // SAFETY: caller upholds mutator/root and initialization invariants.
        unsafe {
            self.alloc_tagged_words_with_scan(type_index, payload_words, ScanKind::AllTagged, true)
        }
    }

    /// # Safety
    /// Caller guarantees `scan_kind` accurately describes pointer slots in payload.
    pub unsafe fn alloc_tagged_words_with_scan(
        &mut self,
        type_index: TypeIndex,
        payload_words: usize,
        scan_kind: ScanKind,
        uninit: bool,
    ) -> Option<NonNull<u8>> {
        if let Ok(small_words) = u16::try_from(payload_words) {
            // SAFETY: caller upholds mutator/root, `scan_kind`, and initialization invariants.
            return unsafe {
                self.alloc_with_role_and_scan(
                    type_index,
                    small_words,
                    PayloadRole::Ordinary,
                    scan_kind,
                    uninit,
                )
            };
        }
        if payload_words > MAX_LARGE_TAGGED_WORDS {
            return None;
        }
        let payload_bytes = payload_words.checked_mul(8)?;
        let header_offset = LARGE_TAGGED_PREFIX_BYTES + ObjectHeader::SIZE;
        let total_size = header_offset.checked_add(payload_bytes)?;
        let layout = Layout::from_size_align(total_size, 8).ok()?;
        // SAFETY: `total_size >= 24 > 0` and alignment is 8.
        let block_ptr = unsafe { alloc_zeroed(layout) };
        if block_ptr.is_null() {
            return None;
        }
        let stripe = self.next_stripe();
        let header =
            ObjectHeader::new_large_tagged_with_stripe_and_scan(type_index, stripe, scan_kind);
        // SAFETY: `block_ptr` owns `total_size >= header_offset` 8-byte aligned writable bytes.
        let payload_ptr = unsafe {
            block_ptr.cast::<u64>().write(payload_words as u64);
            block_ptr
                .add(LARGE_TAGGED_PREFIX_BYTES)
                .cast::<ObjectHeader>()
                .write(header);
            block_ptr.add(header_offset)
        };
        self.register_large_object(payload_ptr as usize, total_size);
        let prev = *self.alloc_count.get_mut();
        *self.alloc_count.get_mut() = prev.wrapping_add(1);
        NonNull::new(payload_ptr)
    }

    /// # Safety
    /// Caller must hold an active mutator operation and publish the returned pointer
    /// into a registered root before another allocation or safepoint.
    pub unsafe fn alloc_external_rc(
        &mut self,
        type_index: TypeIndex,
        handle: ExternalRcHandle,
        offset: usize,
        len: usize,
    ) -> Option<NonNull<u8>> {
        if offset.checked_add(len)? > handle.capacity() {
            return None;
        }
        // SAFETY: caller upholds mutator/root invariants; shell words are populated immediately below.
        let ptr = unsafe {
            self.alloc_with_role_and_scan(
                type_index,
                EXTERNAL_RC_SHELL_WORDS,
                PayloadRole::ExternalRc,
                ScanKind::Leaf,
                true,
            )?
        };
        let words = ptr.as_ptr().cast::<u64>();
        // SAFETY: `ptr` owns `EXTERNAL_RC_SHELL_WORDS` (3) aligned `u64` words; `register_shell` writes word 0.
        unsafe {
            words.add(1).write(offset as u64);
            words.add(2).write(len as u64);
            external_rc::register_shell(ptr.as_ptr(), handle);
        }
        Some(ptr)
    }

    unsafe fn alloc_raw_object(
        &mut self,
        header: ObjectHeader,
        payload_bytes: usize,
    ) -> Option<NonNull<u8>> {
        let total_size = ObjectHeader::SIZE.checked_add(payload_bytes)?;
        if total_size <= LARGE_OBJECT_THRESHOLD {
            let addr = self.alloc_small_raw(total_size);
            if addr == 0 {
                return None;
            }
            let block_ptr = addr as *mut u8;
            // SAFETY: `block_ptr` owns `total_size` pre-zeroed 8-byte aligned bytes in an Immix-style block.
            let payload_ptr = unsafe {
                block_ptr.cast::<ObjectHeader>().write(header);
                block_ptr.add(ObjectHeader::SIZE)
            };
            self.record_small_alloc_bytes(total_size);
            let prev = *self.alloc_count.get_mut();
            *self.alloc_count.get_mut() = prev.wrapping_add(1);
            return NonNull::new(payload_ptr);
        }

        let layout = Layout::from_size_align(total_size, 8).ok()?;
        // SAFETY: `total_size > LARGE_OBJECT_THRESHOLD > 0` and alignment is 8.
        let block_ptr = unsafe { alloc_zeroed(layout) };
        if block_ptr.is_null() {
            return None;
        }
        // SAFETY: `block_ptr` owns `total_size` 8-byte aligned zeroed bytes.
        let payload_ptr = unsafe {
            block_ptr.cast::<ObjectHeader>().write(header);
            block_ptr.add(ObjectHeader::SIZE)
        };
        self.register_large_object(payload_ptr as usize, total_size);
        let prev = *self.alloc_count.get_mut();
        *self.alloc_count.get_mut() = prev.wrapping_add(1);
        NonNull::new(payload_ptr)
    }

    fn register_large_object(&mut self, payload_addr: usize, total_size: usize) {
        stats::add_bytes_allocated_los(total_size as u64);
        let m = &mut *self.mutator;
        m.local_large_objects.push(payload_addr);
        m.local_large_bytes = m.local_large_bytes.saturating_add(total_size);
        if m.local_large_bytes >= 256 * 1024 {
            flush_large_batch(m);
        }
    }

    // Write barriers: no-ops on Windows non-generational mark-sweep.

    /// # Safety
    /// API parity with Unix MMTk backend.
    #[inline(always)]
    pub unsafe fn write_barrier_post(
        &mut self,
        _src_payload: *mut u8,
        _slot: *mut u64,
        _target_raw: u64,
    ) {
    }

    /// # Safety
    /// API parity with Unix MMTk backend.
    #[inline(always)]
    pub unsafe fn write_barrier_object(&mut self, _src_payload: *mut u8) {}

    /// # Safety
    /// API parity with Unix MMTk backend.
    #[inline(always)]
    pub unsafe fn write_barrier_slow(&mut self, _src_payload: *mut u8) {}

    #[inline(always)]
    pub fn should_yield(&self) -> bool {
        GC_FLAGS.gc_requested.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn safe_point(&self) {
        if self.should_yield() {
            mutators::poll(self.tls);
        }
        // Fast short-circuit: check relaxed atomic BEFORE consulting mutator state.
        if external_rc::is_gc_needed()
            && mutators::can_initiate_gc_slot(&self.mutator_slot)
            && external_rc::take_gc_needed()
        {
            // SAFETY: `can_initiate_gc_slot` verifies a top-level active session with published roots.
            unsafe {
                let _ = self.collect_garbage();
            }
        }
    }

    pub fn alloc_count(&self) -> usize {
        self.alloc_count.load(Ordering::Relaxed)
    }

    /// # Safety
    /// `payload_ptr` must originate from `Heap::alloc_object` / `alloc_byte_buffer`.
    #[inline]
    pub unsafe fn header_of(payload_ptr: NonNull<u8>) -> &'static mut ObjectHeader {
        unsafe { ObjectHeader::from_payload_ptr_mut(payload_ptr.as_ptr()) }
    }
}

fn flush_large_batch(m: &mut WinMutator) {
    if m.local_large_objects.is_empty() {
        m.local_large_bytes = 0;
        return;
    }
    let col = collector_default();
    let live_approx = col.live_bytes_approx.load(Ordering::Relaxed);
    let mut guard = col.state.lock().unwrap();
    guard
        .flushed_large_objects
        .append(&mut m.local_large_objects);
    guard.allocated_since_gc = guard.allocated_since_gc.saturating_add(m.local_large_bytes);
    m.local_large_bytes = 0;
    if live_approx.saturating_add(guard.allocated_since_gc) >= guard.next_gc_threshold
        && guard.requested_ticket == guard.completed_ticket
    {
        guard.requested_ticket += 1;
        GC_FLAGS.gc_requested.store(true, Ordering::Release);
        col.worker_cv.notify_one();
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        self.flush_local_bytes();
        let lifecycle = mutators::lifecycle();
        flush_large_batch(&mut self.mutator);
        lifecycle.unregister(self.tls);
    }
}

pub fn gc_init_with_dynamic_bounds(
    config: &GcConfig,
    min_heap_size: usize,
    max_heap_size: usize,
) -> Heap {
    let (min_bound, max_bound) = if config.heap_size > 0 {
        (config.heap_size, config.heap_size.max(max_heap_size))
    } else {
        (min_heap_size, max_heap_size)
    };
    let col = collector_with_bounds(min_bound, max_bound);
    if col.live_bytes_approx.load(Ordering::Relaxed) == 0 {
        let external_pressure_basis = if config.heap_size > 0 {
            config.heap_size
        } else {
            min_bound.clamp(32 * 1024 * 1024, 64 * 1024 * 1024)
        };
        external_rc::init_pressure_threshold(external_pressure_basis);
    }
    let tls_identity = Box::new(0u8);
    let addr = (&*tls_identity as *const u8) as usize;
    let tls = VMMutatorThread(VMThread(OpaquePointer::from_address(addr)));
    let lifecycle = mutators::lifecycle();
    let mut mutator = Box::new(WinMutator::new());
    let mutator_slot = lifecycle.register(tls, &mut *mutator);
    Heap {
        mutator,
        tls,
        mutator_slot,
        stripe_cursor: (addr >> 4) as u32 & 0x3F,
        alloc_count: AtomicUsize::new(0),
        local_small_bytes: 0,
        _tls_identity: tls_identity,
    }
}

pub fn gc_init(config: &GcConfig) -> Heap {
    gc_init_with_dynamic_bounds(config, DEFAULT_MIN_HEAP_SIZE, DEFAULT_MAX_HEAP_SIZE)
}
