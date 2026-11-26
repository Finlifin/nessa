//! Low-overhead GC telemetry, pause breakdown, and JSON stats export.
//!
//! Hot-path counters avoid global atomic contention by sharding per-worker
//! tracing counters across cache-line-aligned slots and batching small-object
//! byte accounting per mutator [`crate::Heap`].

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const SCAN_SHARDS: usize = 16;

#[repr(align(64))]
struct AlignedCounter {
    scanned: AtomicU64,
    leaf_skipped: AtomicU64,
}

impl AlignedCounter {
    const fn new() -> Self {
        Self {
            scanned: AtomicU64::new(0),
            leaf_skipped: AtomicU64::new(0),
        }
    }
}

static SCAN_COUNTERS: [AlignedCounter; SCAN_SHARDS] = [
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
    AlignedCounter::new(),
];

static MINOR_GC_COUNT: AtomicU64 = AtomicU64::new(0);
static MAJOR_GC_COUNT: AtomicU64 = AtomicU64::new(0);
static TOTAL_PAUSE_NS: AtomicU64 = AtomicU64::new(0);
static MINOR_PAUSE_NS: AtomicU64 = AtomicU64::new(0);
static MAJOR_PAUSE_NS: AtomicU64 = AtomicU64::new(0);
static STOP_HANDSHAKE_NS: AtomicU64 = AtomicU64::new(0);
static ROOT_SCAN_NS: AtomicU64 = AtomicU64::new(0);
static WEAK_SWEEP_NS: AtomicU64 = AtomicU64::new(0);

static BYTES_ALLOCATED_SMALL: AtomicU64 = AtomicU64::new(0);
static BYTES_ALLOCATED_LOS: AtomicU64 = AtomicU64::new(0);
static BYTES_ALLOCATED_EXTERNAL_RC: AtomicU64 = AtomicU64::new(0);
static EXTERNAL_RC_SWEPT: AtomicU64 = AtomicU64::new(0);

static LAST_HEAP_USED_BYTES: AtomicUsize = AtomicUsize::new(0);
static LAST_HEAP_TOTAL_BYTES: AtomicUsize = AtomicUsize::new(0);

static ACTIVE_PLAN_NAME: Mutex<Option<&'static str>> = Mutex::new(None);
static PAUSE_SAMPLES_NS: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// Point-in-time snapshot of process-wide GC telemetry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcStatsSnapshot {
    pub plan: String,
    pub minor_gc_count: u64,
    pub major_gc_count: u64,
    pub total_gc_count: u64,
    pub total_pause_ns: u64,
    pub minor_pause_ns: u64,
    pub major_pause_ns: u64,
    pub stop_handshake_ns: u64,
    pub root_scan_ns: u64,
    pub weak_sweep_ns: u64,
    pub pause_p50_ns: u64,
    pub pause_p95_ns: u64,
    pub pause_p99_ns: u64,
    pub pause_max_ns: u64,
    pub bytes_allocated_small: u64,
    pub bytes_allocated_los: u64,
    pub bytes_allocated_external_rc: u64,
    pub heap_used_bytes: usize,
    pub heap_total_bytes: usize,
    pub objects_scanned: u64,
    pub objects_leaf_skipped: u64,
    pub external_rc_swept: u64,
    pub external_live_bytes: usize,
    pub external_shell_count: usize,
}

impl GcStatsSnapshot {
    /// Format this snapshot as a compact JSON object without external dependencies.
    pub fn to_json(&self) -> String {
        format!(
            concat!(
                "{{\n",
                "  \"plan\": \"{}\",\n",
                "  \"minor_gc_count\": {},\n",
                "  \"major_gc_count\": {},\n",
                "  \"total_gc_count\": {},\n",
                "  \"total_pause_ns\": {},\n",
                "  \"minor_pause_ns\": {},\n",
                "  \"major_pause_ns\": {},\n",
                "  \"stop_handshake_ns\": {},\n",
                "  \"root_scan_ns\": {},\n",
                "  \"weak_sweep_ns\": {},\n",
                "  \"pause_p50_ns\": {},\n",
                "  \"pause_p95_ns\": {},\n",
                "  \"pause_p99_ns\": {},\n",
                "  \"pause_max_ns\": {},\n",
                "  \"bytes_allocated_small\": {},\n",
                "  \"bytes_allocated_los\": {},\n",
                "  \"bytes_allocated_external_rc\": {},\n",
                "  \"heap_used_bytes\": {},\n",
                "  \"heap_total_bytes\": {},\n",
                "  \"objects_scanned\": {},\n",
                "  \"objects_leaf_skipped\": {},\n",
                "  \"external_rc_swept\": {},\n",
                "  \"external_live_bytes\": {},\n",
                "  \"external_shell_count\": {}\n",
                "}}\n"
            ),
            self.plan,
            self.minor_gc_count,
            self.major_gc_count,
            self.total_gc_count,
            self.total_pause_ns,
            self.minor_pause_ns,
            self.major_pause_ns,
            self.stop_handshake_ns,
            self.root_scan_ns,
            self.weak_sweep_ns,
            self.pause_p50_ns,
            self.pause_p95_ns,
            self.pause_p99_ns,
            self.pause_max_ns,
            self.bytes_allocated_small,
            self.bytes_allocated_los,
            self.bytes_allocated_external_rc,
            self.heap_used_bytes,
            self.heap_total_bytes,
            self.objects_scanned,
            self.objects_leaf_skipped,
            self.external_rc_swept,
            self.external_live_bytes,
            self.external_shell_count,
        )
    }
}

pub(crate) fn set_active_plan_name(name: &'static str) {
    let mut guard = ACTIVE_PLAN_NAME.lock().unwrap();
    *guard = Some(name);
}

#[inline]
pub(crate) fn add_bytes_allocated_small(bytes: u64) {
    if bytes != 0 {
        BYTES_ALLOCATED_SMALL.fetch_add(bytes, Ordering::Relaxed);
    }
}

#[inline]
pub(crate) fn add_bytes_allocated_los(bytes: u64) {
    if bytes != 0 {
        BYTES_ALLOCATED_LOS.fetch_add(bytes, Ordering::Relaxed);
    }
}

#[inline]
pub(crate) fn add_bytes_allocated_external_rc(bytes: u64) {
    if bytes != 0 {
        BYTES_ALLOCATED_EXTERNAL_RC.fetch_add(bytes, Ordering::Relaxed);
    }
}

#[inline]
pub(crate) fn record_object_scanned(shard_hint: usize) {
    SCAN_COUNTERS[shard_hint & (SCAN_SHARDS - 1)]
        .scanned
        .fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_object_leaf_skipped(shard_hint: usize) {
    SCAN_COUNTERS[shard_hint & (SCAN_SHARDS - 1)]
        .leaf_skipped
        .fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn add_external_rc_swept(count: u64) {
    if count != 0 {
        EXTERNAL_RC_SWEPT.fetch_add(count, Ordering::Relaxed);
    }
}

#[inline]
pub(crate) fn add_stop_handshake_ns(ns: u64) {
    STOP_HANDSHAKE_NS.fetch_add(ns, Ordering::Relaxed);
}

#[inline]
pub(crate) fn add_root_scan_ns(ns: u64) {
    ROOT_SCAN_NS.fetch_add(ns, Ordering::Relaxed);
}

#[inline]
pub(crate) fn add_weak_sweep_ns(ns: u64) {
    WEAK_SWEEP_NS.fetch_add(ns, Ordering::Relaxed);
}

pub(crate) fn record_gc_cycle(
    is_major: bool,
    pause_ns: u64,
    used_bytes: usize,
    total_bytes: usize,
) {
    if is_major {
        MAJOR_GC_COUNT.fetch_add(1, Ordering::Relaxed);
        MAJOR_PAUSE_NS.fetch_add(pause_ns, Ordering::Relaxed);
    } else {
        MINOR_GC_COUNT.fetch_add(1, Ordering::Relaxed);
        MINOR_PAUSE_NS.fetch_add(pause_ns, Ordering::Relaxed);
    }
    TOTAL_PAUSE_NS.fetch_add(pause_ns, Ordering::Relaxed);
    LAST_HEAP_USED_BYTES.store(used_bytes, Ordering::Relaxed);
    LAST_HEAP_TOTAL_BYTES.store(total_bytes, Ordering::Relaxed);

    if let Ok(mut samples) = PAUSE_SAMPLES_NS.lock() {
        const MAX_SAMPLES: usize = 16_384;
        if samples.len() >= MAX_SAMPLES {
            // Keep bounded memory for very long-running processes by retaining the latest half.
            let drain_end = samples.len() / 2;
            samples.drain(0..drain_end);
        }
        samples.push(pause_ns);
    }
}

fn percentile(sorted: &[u64], numerator: usize, denominator: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) * numerator) / denominator;
    sorted[idx]
}

/// Capture a snapshot of current process-wide GC telemetry.
pub fn gc_stats() -> GcStatsSnapshot {
    let minor_gc_count = MINOR_GC_COUNT.load(Ordering::Relaxed);
    let major_gc_count = MAJOR_GC_COUNT.load(Ordering::Relaxed);

    let (pause_p50_ns, pause_p95_ns, pause_p99_ns, pause_max_ns) = {
        let samples = PAUSE_SAMPLES_NS.lock().unwrap();
        if samples.is_empty() {
            (0, 0, 0, 0)
        } else {
            let mut sorted = samples.clone();
            sorted.sort_unstable();
            (
                percentile(&sorted, 50, 100),
                percentile(&sorted, 95, 100),
                percentile(&sorted, 99, 100),
                *sorted.last().unwrap_or(&0),
            )
        }
    };

    let mut objects_scanned = 0u64;
    let mut objects_leaf_skipped = 0u64;
    for shard in &SCAN_COUNTERS {
        objects_scanned = objects_scanned.saturating_add(shard.scanned.load(Ordering::Relaxed));
        objects_leaf_skipped =
            objects_leaf_skipped.saturating_add(shard.leaf_skipped.load(Ordering::Relaxed));
    }

    let (live_used, live_total) = crate::current_heap_bytes_snapshot();
    let heap_used_bytes = if live_used != 0 {
        live_used
    } else {
        LAST_HEAP_USED_BYTES.load(Ordering::Relaxed)
    };
    let heap_total_bytes = if live_total != 0 {
        live_total
    } else {
        LAST_HEAP_TOTAL_BYTES.load(Ordering::Relaxed)
    };

    let plan = ACTIVE_PLAN_NAME
        .lock()
        .unwrap()
        .unwrap_or("uninitialized")
        .to_string();

    GcStatsSnapshot {
        plan,
        minor_gc_count,
        major_gc_count,
        total_gc_count: minor_gc_count.saturating_add(major_gc_count),
        total_pause_ns: TOTAL_PAUSE_NS.load(Ordering::Relaxed),
        minor_pause_ns: MINOR_PAUSE_NS.load(Ordering::Relaxed),
        major_pause_ns: MAJOR_PAUSE_NS.load(Ordering::Relaxed),
        stop_handshake_ns: STOP_HANDSHAKE_NS.load(Ordering::Relaxed),
        root_scan_ns: ROOT_SCAN_NS.load(Ordering::Relaxed),
        weak_sweep_ns: WEAK_SWEEP_NS.load(Ordering::Relaxed),
        pause_p50_ns,
        pause_p95_ns,
        pause_p99_ns,
        pause_max_ns,
        bytes_allocated_small: BYTES_ALLOCATED_SMALL.load(Ordering::Relaxed),
        bytes_allocated_los: BYTES_ALLOCATED_LOS.load(Ordering::Relaxed),
        bytes_allocated_external_rc: BYTES_ALLOCATED_EXTERNAL_RC.load(Ordering::Relaxed),
        heap_used_bytes,
        heap_total_bytes,
        objects_scanned,
        objects_leaf_skipped,
        external_rc_swept: EXTERNAL_RC_SWEPT.load(Ordering::Relaxed),
        external_live_bytes: crate::external_live_bytes(),
        external_shell_count: crate::external_shell_count(),
    }
}

/// If `NESSA_GC_STATS_JSON` is set to a non-empty file path, write the current
/// [`GcStatsSnapshot`] as JSON to that path and return `Ok(true)`.
pub fn dump_stats_json_if_configured() -> std::io::Result<bool> {
    let Ok(path) = std::env::var("NESSA_GC_STATS_JSON") else {
        return Ok(false);
    };
    let path = path.trim();
    if path.is_empty() {
        return Ok(false);
    }
    let json = gc_stats().to_json();
    std::fs::write(path, json)?;
    Ok(true)
}
