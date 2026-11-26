//! Mutator lifecycle and stop-the-world epochs.
//!
//! An operation publishes all of its roots before becoming idle. Collection
//! waits for every running operation to stop, and freezes registration and
//! destruction until its snapshot has been released.
//!
//! ## Fast-path synchronization
//!
//! Entering and leaving a [`MutatorSession`] avoids the global coordinator
//! mutex on the common (non-STW) path using a per-mutator [`MutatorSlot`]
//! atomic state word paired with a Dekker `SeqCst` handshake against
//! `Coordinator::phase_atomic`. Two separate condition variables
//! (`collector_cv` and `mutators_cv`) prevent thundering-herd wakeups when
//! multiple mutators park for collection.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

#[cfg(windows)]
use crate::win_gc::{VMMutatorThread, VMThread, WinMutator};
#[cfg(unix)]
use mmtk::Mutator;
#[cfg(unix)]
use mmtk::util::opaque_pointer::{VMMutatorThread, VMThread};

use crate::GC_FLAGS;
#[cfg(unix)]
use crate::NessaVM;

#[cfg(unix)]
pub(crate) type RawMutator = Mutator<NessaVM>;
#[cfg(windows)]
pub(crate) type RawMutator = WinMutator;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Phase {
    Normal = 0,
    Stopping = 1,
    Collecting = 2,
}

const DEPTH_MASK: u32 = 0x3FFF_FFFF;
const STOPPED_BIT: u32 = 1 << 30;

static NEXT_THREAD_TOKEN: AtomicU64 = AtomicU64::new(1);

#[inline]
fn fast_tid() -> u64 {
    thread_local! {
        static TID: u64 = NEXT_THREAD_TOKEN.fetch_add(1, Ordering::Relaxed);
    }
    TID.with(|&id| id)
}

#[derive(Default)]
struct ThreadActiveMutators {
    primary_id: usize,
    primary_depth: usize,
    extra: Vec<(usize, usize)>,
}

impl ThreadActiveMutators {
    #[inline]
    fn enter(&mut self, id: usize) {
        if self.primary_depth == 0 {
            self.primary_id = id;
            self.primary_depth = 1;
        } else if self.primary_id == id {
            self.primary_depth += 1;
        } else if let Some((_, depth)) = self.extra.iter_mut().find(|(other, _)| *other == id) {
            *depth += 1;
        } else {
            self.extra.push((id, 1));
        }
    }

    #[inline]
    fn leave(&mut self, id: usize) {
        if self.primary_id == id && self.primary_depth > 0 {
            self.primary_depth -= 1;
            if self.primary_depth == 0 {
                if let Some((next_id, next_depth)) = self.extra.pop() {
                    self.primary_id = next_id;
                    self.primary_depth = next_depth;
                } else {
                    self.primary_id = 0;
                }
            }
            return;
        }
        if let Some(pos) = self.extra.iter().position(|(other, _)| *other == id) {
            self.extra[pos].1 -= 1;
            if self.extra[pos].1 == 0 {
                self.extra.swap_remove(pos);
            }
        }
    }

    #[inline]
    fn has_any(&self) -> bool {
        self.primary_depth != 0 || !self.extra.is_empty()
    }

    #[inline]
    fn has_other(&self, id: usize) -> bool {
        (self.primary_depth != 0 && self.primary_id != id)
            || self
                .extra
                .iter()
                .any(|&(other, depth)| other != id && depth != 0)
    }

    #[inline]
    fn is_exclusive_top_level(&self, id: usize) -> bool {
        self.primary_id == id && self.primary_depth == 1 && self.extra.is_empty()
    }
}

thread_local! {
    static THREAD_ACTIVE: RefCell<ThreadActiveMutators> = const {
        RefCell::new(ThreadActiveMutators {
            primary_id: 0,
            primary_depth: 0,
            extra: Vec::new(),
        })
    };
}

/// Per-mutator atomic coordination state shared between [`crate::Heap`] and [`Coordinator`].
pub(crate) struct MutatorSlot {
    identity: usize,
    pointer: usize,
    /// Packed atomic state: bits `0..=29` = active operation depth, bit `30` = stopped for GC.
    state: AtomicU32,
    /// Owning thread token (`fast_tid()`), or `0` when idle.
    owner_tid: AtomicU64,
}

impl MutatorSlot {
    fn new(identity: usize, pointer: usize) -> Self {
        Self {
            identity,
            pointer,
            state: AtomicU32::new(0),
            owner_tid: AtomicU64::new(0),
        }
    }

    #[inline]
    fn is_running(&self) -> bool {
        let st = self.state.load(Ordering::SeqCst);
        (st & DEPTH_MASK) != 0 && (st & STOPPED_BIT) == 0
    }

    #[cfg(test)]
    fn depth(&self) -> u32 {
        self.state.load(Ordering::SeqCst) & DEPTH_MASK
    }

    #[cfg(test)]
    fn stopped(&self) -> bool {
        (self.state.load(Ordering::SeqCst) & STOPPED_BIT) != 0
    }
}

struct Registry {
    entries: BTreeMap<usize, Arc<MutatorSlot>>,
    phase: Phase,
    epoch: u64,
    completed: u64,
    lifecycles: usize,
}

struct Coordinator {
    /// Mirrors `registry.phase` for lock-free Dekker handshakes on `begin`/`end`.
    phase_atomic: AtomicU8,
    registry: Mutex<Registry>,
    /// Wakes only the collector thread waiting in `stop_all()`.
    collector_cv: Condvar,
    /// Wakes parked/waiting mutators on `resume()`.
    mutators_cv: Condvar,
}

impl Coordinator {
    const fn new() -> Self {
        Self {
            phase_atomic: AtomicU8::new(Phase::Normal as u8),
            registry: Mutex::new(Registry {
                entries: BTreeMap::new(),
                phase: Phase::Normal,
                epoch: 0,
                completed: 0,
                lifecycles: 0,
            }),
            collector_cv: Condvar::new(),
            mutators_cv: Condvar::new(),
        }
    }

    fn normal_registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        let mut registry = self.registry.lock().unwrap();
        let thread_running = THREAD_ACTIVE.with(|cell| cell.borrow().has_any());
        while registry.phase != Phase::Normal && !thread_running {
            registry = self.mutators_cv.wait(registry).unwrap();
        }
        registry
    }

    fn lifecycle(&self) -> MutatorLifecycle<'_> {
        self.normal_registry().lifecycles += 1;
        MutatorLifecycle {
            coordinator: self,
            _thread_bound: PhantomData,
        }
    }

    #[cfg(test)]
    fn register(&self, identity: usize, pointer: usize) -> Arc<MutatorSlot> {
        let lifecycle = self.lifecycle();
        lifecycle.register_raw(identity, pointer)
    }

    #[cfg(test)]
    fn unregister(&self, identity: usize) {
        self.lifecycle().unregister_raw(identity);
    }

    fn register_reserved(&self, identity: usize, pointer: usize) -> Arc<MutatorSlot> {
        let slot = Arc::new(MutatorSlot::new(identity, pointer));
        let previous = self
            .registry
            .lock()
            .unwrap()
            .entries
            .insert(identity, Arc::clone(&slot));
        assert!(previous.is_none(), "mutator identity registered twice");
        slot
    }

    fn unregister_reserved(&self, identity: usize) {
        let mut registry = self.registry.lock().unwrap();
        let slot = registry
            .entries
            .get(&identity)
            .expect("mutator is registered");
        assert_eq!(
            slot.state.load(Ordering::SeqCst) & DEPTH_MASK,
            0,
            "cannot destroy a mutator during an operation"
        );
        registry.entries.remove(&identity);
    }

    #[cfg(test)]
    fn slot_for(&self, identity: usize) -> Arc<MutatorSlot> {
        Arc::clone(
            self.registry
                .lock()
                .unwrap()
                .entries
                .get(&identity)
                .expect("mutator is registered"),
        )
    }

    #[inline]
    fn begin_slot<'a>(
        &'a self,
        slot: &Arc<MutatorSlot>,
        reject_cross_mutator: bool,
    ) -> Result<MutatorSession<'a>, MutatorAccessError> {
        let identity = slot.identity;
        if reject_cross_mutator && THREAD_ACTIVE.with(|cell| cell.borrow().has_other(identity)) {
            return Err(MutatorAccessError::CrossMutatorReentry);
        }
        let tid = fast_tid();
        let cur = slot.state.load(Ordering::Relaxed);
        let cur_depth = cur & DEPTH_MASK;
        if cur_depth != 0 {
            assert_eq!(
                slot.owner_tid.load(Ordering::Relaxed),
                tid,
                "mutator operations must be exclusive"
            );
            assert_eq!(cur & STOPPED_BIT, 0, "cannot reenter a stopped mutator");
            slot.state.store(cur + 1, Ordering::Relaxed);
            THREAD_ACTIVE.with(|cell| cell.borrow_mut().enter(identity));
            return Ok(MutatorSession {
                coordinator: self,
                slot: Arc::as_ptr(slot),
                _thread_bound: PhantomData,
            });
        }

        // If this thread already holds another active mutator operation, the collector
        // is already waiting for this thread, so entering cannot block on STW.
        if THREAD_ACTIVE.with(|cell| cell.borrow().has_any()) {
            slot.owner_tid.store(tid, Ordering::Relaxed);
            slot.state.store(1, Ordering::Release);
            THREAD_ACTIVE.with(|cell| cell.borrow_mut().enter(identity));
            return Ok(MutatorSession {
                coordinator: self,
                slot: Arc::as_ptr(slot),
                _thread_bound: PhantomData,
            });
        }

        // Lock-free Dekker fast path: publish active state with SeqCst before reading phase.
        slot.owner_tid.store(tid, Ordering::Relaxed);
        slot.state.store(1, Ordering::SeqCst);
        if self.phase_atomic.load(Ordering::SeqCst) == Phase::Normal as u8 {
            THREAD_ACTIVE.with(|cell| cell.borrow_mut().enter(identity));
            return Ok(MutatorSession {
                coordinator: self,
                slot: Arc::as_ptr(slot),
                _thread_bound: PhantomData,
            });
        }

        // Slow path: STW is in progress; retract speculative claim and wait for resume.
        slot.owner_tid.store(0, Ordering::Relaxed);
        slot.state.store(0, Ordering::SeqCst);
        self.begin_slot_slow(slot, tid)
    }

    #[cold]
    fn begin_slot_slow<'a>(
        &'a self,
        slot: &Arc<MutatorSlot>,
        tid: u64,
    ) -> Result<MutatorSession<'a>, MutatorAccessError> {
        let mut registry = self.registry.lock().unwrap();
        // Wake collector in case `stop_all()` observed our speculative `state == 1`.
        self.collector_cv.notify_one();
        while registry.phase != Phase::Normal {
            registry = self.mutators_cv.wait(registry).unwrap();
        }
        let cur = slot.state.load(Ordering::Relaxed);
        let cur_depth = cur & DEPTH_MASK;
        if cur_depth != 0 {
            assert_eq!(
                slot.owner_tid.load(Ordering::Relaxed),
                tid,
                "mutator operations must be exclusive"
            );
            assert_eq!(cur & STOPPED_BIT, 0, "cannot reenter a stopped mutator");
            slot.state.store(cur + 1, Ordering::Relaxed);
        } else {
            slot.owner_tid.store(tid, Ordering::Relaxed);
            slot.state.store(1, Ordering::SeqCst);
        }
        THREAD_ACTIVE.with(|cell| cell.borrow_mut().enter(slot.identity));
        Ok(MutatorSession {
            coordinator: self,
            slot: Arc::as_ptr(slot),
            _thread_bound: PhantomData,
        })
    }

    #[cfg(test)]
    fn begin(&self, identity: usize) -> MutatorSession<'_> {
        let slot = self.slot_for(identity);
        self.begin_slot(&slot, false).unwrap()
    }

    #[inline]
    fn end_slot(&self, slot_ptr: *const MutatorSlot) {
        // SAFETY: While `MutatorSession` is live, `slot.state` has `depth >= 1`,
        // preventing `unregister_reserved` from dropping the `Arc<MutatorSlot>`.
        let slot = unsafe { &*slot_ptr };
        let identity = slot.identity;
        let cur = slot.state.load(Ordering::Relaxed);
        let depth = cur & DEPTH_MASK;
        assert_ne!(depth, 0, "operation owns a live mutator");
        assert_eq!(slot.owner_tid.load(Ordering::Relaxed), fast_tid());
        assert_eq!(cur & STOPPED_BIT, 0);

        THREAD_ACTIVE.with(|cell| cell.borrow_mut().leave(identity));

        if depth > 1 {
            slot.state.store(cur - 1, Ordering::Relaxed);
            return;
        }

        // Transitioning running -> idle. Publish with SeqCst before reading phase.
        slot.owner_tid.store(0, Ordering::Relaxed);
        slot.state.store(0, Ordering::SeqCst);
        // Do NOT dereference `slot` past this point; `unregister` may now proceed.

        if self.phase_atomic.load(Ordering::SeqCst) != Phase::Normal as u8 || cfg!(test) {
            self.end_slot_notify();
        }
    }

    #[cold]
    fn end_slot_notify(&self) {
        let _registry = self.registry.lock().unwrap();
        self.collector_cv.notify_one();
        #[cfg(test)]
        self.mutators_cv.notify_all();
    }

    fn stop_all(&self) -> Vec<usize> {
        let mut registry = self.registry.lock().unwrap();
        assert_eq!(registry.phase, Phase::Normal, "collections cannot overlap");
        registry.epoch += 1;
        registry.phase = Phase::Stopping;
        self.phase_atomic
            .store(Phase::Stopping as u8, Ordering::SeqCst);
        #[cfg(test)]
        self.mutators_cv.notify_all();
        while registry.lifecycles != 0 || registry.entries.values().any(|slot| slot.is_running()) {
            registry = self.collector_cv.wait(registry).unwrap();
        }
        registry.phase = Phase::Collecting;
        self.phase_atomic
            .store(Phase::Collecting as u8, Ordering::SeqCst);
        #[cfg(test)]
        self.mutators_cv.notify_all();
        registry.entries.values().map(|slot| slot.pointer).collect()
    }

    fn resume(&self) {
        let mut registry = self.registry.lock().unwrap();
        assert_eq!(registry.phase, Phase::Collecting);
        registry.completed = registry.epoch;
        registry.phase = Phase::Normal;
        self.phase_atomic
            .store(Phase::Normal as u8, Ordering::SeqCst);
        self.mutators_cv.notify_all();
    }

    fn park(&self, identity: usize, allocation_request: bool) {
        let mut registry = self.registry.lock().unwrap();
        // A poll can race resume. It must not accidentally wait for the next GC.
        if !allocation_request && registry.phase == Phase::Normal {
            return;
        }
        // Allocation can block before the collector enters Stopping.
        let target = registry.epoch + u64::from(registry.phase == Phase::Normal);
        let slot = Arc::clone(
            registry
                .entries
                .get(&identity)
                .expect("mutator is registered"),
        );
        let cur = slot.state.load(Ordering::SeqCst);
        assert_ne!(
            cur & DEPTH_MASK,
            0,
            "GC blocking requires an active operation"
        );
        assert_eq!(slot.owner_tid.load(Ordering::Relaxed), fast_tid());
        slot.state.fetch_or(STOPPED_BIT, Ordering::SeqCst);
        // Wake ONLY the collector (no thundering herd across parked mutators).
        self.collector_cv.notify_one();
        #[cfg(test)]
        self.mutators_cv.notify_all();
        while registry.completed < target || registry.phase != Phase::Normal {
            registry = self.mutators_cv.wait(registry).unwrap();
        }
        slot.state.fetch_and(!STOPPED_BIT, Ordering::SeqCst);
    }

    #[inline]
    fn can_initiate_gc_slot(&self, slot: &MutatorSlot) -> bool {
        if self.phase_atomic.load(Ordering::Acquire) != Phase::Normal as u8 {
            return false;
        }
        let st = slot.state.load(Ordering::Relaxed);
        if st != 1 {
            return false;
        }
        if slot.owner_tid.load(Ordering::Relaxed) != fast_tid() {
            return false;
        }
        THREAD_ACTIVE.with(|cell| cell.borrow().is_exclusive_top_level(slot.identity))
    }
}

static COORDINATOR: Coordinator = Coordinator::new();

/// A running mutator operation. Its roots must be published before it ends.
/// This guard is bound to its entering thread, including for nested operations.
pub struct MutatorSession<'a> {
    coordinator: &'a Coordinator,
    slot: *const MutatorSlot,
    _thread_bound: PhantomData<Rc<()>>,
}

/// Reserves mutator construction/destruction while a collector starts waiting.
pub(crate) struct MutatorLifecycle<'a> {
    coordinator: &'a Coordinator,
    _thread_bound: PhantomData<Rc<()>>,
}

impl MutatorLifecycle<'_> {
    fn register_raw(&self, identity: usize, pointer: usize) -> Arc<MutatorSlot> {
        self.coordinator.register_reserved(identity, pointer)
    }
    fn unregister_raw(&self, identity: usize) {
        self.coordinator.unregister_reserved(identity);
    }
    pub(crate) fn register(
        &self,
        tls: VMMutatorThread,
        pointer: *mut RawMutator,
    ) -> Arc<MutatorSlot> {
        self.register_raw(identity(tls.0), pointer as usize)
    }
    pub(crate) fn unregister(&self, tls: VMMutatorThread) {
        self.unregister_raw(identity(tls.0));
    }
}

impl Drop for MutatorLifecycle<'_> {
    fn drop(&mut self) {
        let mut registry = self.coordinator.registry.lock().unwrap();
        registry.lifecycles -= 1;
        if registry.lifecycles == 0 {
            self.coordinator.collector_cv.notify_one();
        }
        #[cfg(test)]
        self.coordinator.mutators_cv.notify_all();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum MutatorAccessError {
    CrossMutatorReentry,
}

impl Drop for MutatorSession<'_> {
    #[inline]
    fn drop(&mut self) {
        self.coordinator.end_slot(self.slot);
    }
}

#[inline]
fn identity(tls: VMThread) -> usize {
    tls.0.to_address().as_usize()
}

pub(crate) fn lifecycle() -> MutatorLifecycle<'static> {
    COORDINATOR.lifecycle()
}

#[inline]
pub(crate) fn begin_slot(slot: &Arc<MutatorSlot>) -> MutatorSession<'static> {
    COORDINATOR.begin_slot(slot, false).unwrap()
}

#[inline]
pub(crate) fn begin_execution_slot(
    slot: &Arc<MutatorSlot>,
) -> Result<MutatorSession<'static>, MutatorAccessError> {
    COORDINATOR.begin_slot(slot, true)
}

pub(crate) fn poll(tls: VMMutatorThread) {
    COORDINATOR.park(identity(tls.0), false);
}

#[inline]
pub(crate) fn can_initiate_gc_slot(slot: &MutatorSlot) -> bool {
    COORDINATOR.can_initiate_gc_slot(slot)
}

pub(crate) fn block(tls: VMMutatorThread) {
    COORDINATOR.park(identity(tls.0), true);
}

pub(crate) fn stop_all() -> Vec<*mut RawMutator> {
    let start = std::time::Instant::now();
    // Publish the request before waiting, so running VM loops enter poll.
    GC_FLAGS.gc_requested.store(true, Ordering::Release);
    let stopped: Vec<*mut RawMutator> = COORDINATOR
        .stop_all()
        .into_iter()
        .map(|pointer| pointer as *mut RawMutator)
        .collect();
    crate::stats::add_stop_handshake_ns(start.elapsed().as_nanos() as u64);
    stopped
}

pub(crate) fn resume() {
    // Clear before reopening the epoch. A late poll consults the phase as well.
    GC_FLAGS.gc_requested.store(false, Ordering::Release);
    COORDINATOR.resume();
}

pub(crate) fn contains(tls: VMThread) -> bool {
    COORDINATOR
        .registry
        .lock()
        .unwrap()
        .entries
        .contains_key(&identity(tls))
}

#[cfg(any(unix, test))]
pub(crate) fn lookup(tls: VMMutatorThread) -> *mut RawMutator {
    COORDINATOR
        .registry
        .lock()
        .unwrap()
        .entries
        .get(&identity(tls.0))
        .expect("collector requested an unregistered mutator")
        .pointer as *mut RawMutator
}

#[cfg(any(unix, test))]
pub(crate) fn pointers() -> Vec<*mut RawMutator> {
    COORDINATOR
        .registry
        .lock()
        .unwrap()
        .entries
        .values()
        .map(|slot| slot.pointer as *mut RawMutator)
        .collect()
}

#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn count() -> usize {
    COORDINATOR.registry.lock().unwrap().entries.len()
}

pub(crate) fn completed_collections() -> u64 {
    COORDINATOR.registry.lock().unwrap().completed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    fn wait_for(coordinator: &Coordinator, condition: impl Fn(&Registry) -> bool) {
        let mut registry = coordinator.registry.lock().unwrap();
        while !condition(&registry) {
            let (next, timeout) = coordinator
                .mutators_cv
                .wait_timeout(registry, Duration::from_secs(5))
                .unwrap();
            registry = next;
            assert!(
                !timeout.timed_out(),
                "coordinator did not reach expected state"
            );
        }
    }

    #[test]
    fn collection_waits_for_every_running_mutator() {
        let coordinator = Arc::new(Coordinator::new());
        coordinator.register(1, 101);
        coordinator.register(2, 202);
        coordinator.register(3, 303); // idle engines also belong to the snapshot
        let mut workers = Vec::new();
        let mut permits = Vec::new();
        for identity in [1, 2] {
            let coordinator = Arc::clone(&coordinator);
            let (started_tx, started_rx) = mpsc::channel();
            let (permit_tx, permit_rx) = mpsc::channel();
            workers.push(std::thread::spawn(move || {
                let _session = coordinator.begin(identity);
                started_tx.send(()).unwrap();
                permit_rx.recv().unwrap();
                coordinator.park(identity, false);
            }));
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            permits.push(permit_tx);
        }
        let (collected_tx, collected_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let collector = {
            let coordinator = Arc::clone(&coordinator);
            std::thread::spawn(move || {
                let snapshot = coordinator.stop_all();
                collected_tx.send(snapshot).unwrap();
                resume_rx.recv().unwrap();
                coordinator.resume();
            })
        };
        wait_for(&coordinator, |state| state.phase == Phase::Stopping);
        permits[0].send(()).unwrap();
        wait_for(&coordinator, |state| state.entries[&1].stopped());
        assert_eq!(coordinator.registry.lock().unwrap().phase, Phase::Stopping);
        assert!(collected_rx.try_recv().is_err());
        permits[1].send(()).unwrap();
        assert_eq!(
            collected_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            [101, 202, 303]
        );
        resume_tx.send(()).unwrap();
        collector.join().unwrap();
        for worker in workers {
            worker.join().unwrap();
        }
        let registry = coordinator.registry.lock().unwrap();
        assert_eq!(registry.completed, 1);
        assert!(
            registry
                .entries
                .values()
                .all(|slot| slot.depth() == 0 && !slot.stopped())
        );
    }

    #[test]
    fn allocation_block_can_precede_collection_and_late_poll_returns() {
        let coordinator = Arc::new(Coordinator::new());
        coordinator.register(1, 101);
        let worker = {
            let coordinator = Arc::clone(&coordinator);
            std::thread::spawn(move || {
                let _session = coordinator.begin(1);
                coordinator.park(1, true);
                // GC has completed: an ordinary poll must not wait for epoch 2.
                coordinator.park(1, false);
            })
        };
        wait_for(&coordinator, |state| state.entries[&1].stopped());
        assert_eq!(coordinator.stop_all(), [101]);
        coordinator.resume();
        worker.join().unwrap();
        assert_eq!(coordinator.registry.lock().unwrap().completed, 1);
    }

    #[test]
    fn nested_operations_publish_idle_only_after_outer_drop() {
        let coordinator = Coordinator::new();
        coordinator.register(1, 101);
        let outer = coordinator.begin(1);
        let inner = coordinator.begin(1);
        assert_eq!(coordinator.registry.lock().unwrap().entries[&1].depth(), 2);
        drop(inner);
        assert_eq!(coordinator.registry.lock().unwrap().entries[&1].depth(), 1);
        drop(outer);
        assert_eq!(coordinator.stop_all(), [101]);
        coordinator.resume();
        coordinator.unregister(1);
        assert!(coordinator.registry.lock().unwrap().entries.is_empty());
    }

    #[test]
    fn collection_waits_until_mutator_destruction_finishes() {
        let coordinator = Arc::new(Coordinator::new());
        coordinator.register(1, 101);
        let retirement = coordinator.lifecycle();
        retirement.unregister_raw(1);
        let (snapshot_tx, snapshot_rx) = mpsc::channel();
        let collector = {
            let coordinator = Arc::clone(&coordinator);
            std::thread::spawn(move || {
                snapshot_tx.send(coordinator.stop_all()).unwrap();
                coordinator.resume();
            })
        };
        wait_for(&coordinator, |registry| registry.phase == Phase::Stopping);
        assert!(snapshot_rx.try_recv().is_err());
        drop(retirement); // allocator flush/on_destroy has now completed
        assert!(
            snapshot_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .is_empty()
        );
        collector.join().unwrap();
    }

    #[test]
    fn cross_mutator_execution_reentry_rejected_lock_free() {
        let coordinator = Coordinator::new();
        let slot1 = coordinator.register(10, 1010);
        let slot2 = coordinator.register(20, 2020);
        let s1 = coordinator.begin_slot(&slot1, true).unwrap();
        assert!(coordinator.can_initiate_gc_slot(&slot1));
        assert_eq!(
            coordinator.begin_slot(&slot2, true).err(),
            Some(MutatorAccessError::CrossMutatorReentry)
        );
        // Nested same-mutator execution is allowed and disables top-level GC initiation.
        let s1_inner = coordinator.begin_slot(&slot1, true).unwrap();
        assert!(!coordinator.can_initiate_gc_slot(&slot1));
        drop(s1_inner);
        assert!(coordinator.can_initiate_gc_slot(&slot1));
        drop(s1);
        coordinator.unregister(10);
        coordinator.unregister(20);
    }
}
