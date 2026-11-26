use std::cell::UnsafeCell;

use gc::{
    GcConfig, GcPlan, NessaSlot, RootRegistration, ScanKind, gc_init_with_dynamic_bounds, gc_stats,
};
use type_pool::{Intrinsic, TypeIndex};

#[test]
fn dynamic_heap_grows_past_min_and_parallel_chunked_roots_survive() {
    // Dynamic MemBalancer heap starting at 16 MiB, allowed to grow up to 128 MiB.
    let mut heap = gc_init_with_dynamic_bounds(
        &GcConfig {
            heap_size: 0,
            plan: GcPlan::Immix,
            gc_threads: 2,
        },
        16 * 1024 * 1024,
        128 * 1024 * 1024,
    );

    // Register 4 separate root banks (each with 1,600 slots = 6,400 total > 4096 chunk size)
    // to exercise BOTH parallel `ScanOneRootSource` packets AND chunked root packet submission.
    struct RootBank {
        slots: UnsafeCell<Vec<u64>>,
    }
    unsafe impl Sync for RootBank {}

    unsafe fn scan_bank(ctx: *const (), visitor: &mut dyn FnMut(NessaSlot)) {
        let bank = unsafe { &*ctx.cast::<RootBank>() };
        let slice = unsafe { &*bank.slots.get() };
        for slot in slice {
            visitor(unsafe { NessaSlot::from_raw_ptr(slot as *const u64) });
        }
    }

    let mut banks = Vec::new();
    let mut regs = Vec::new();
    for _ in 0..4usize {
        let bank = Box::new(RootBank {
            slots: UnsafeCell::new(vec![1u64; 1600]),
        });
        let reg = unsafe { RootRegistration::new((&*bank as *const RootBank).cast(), scan_bank) };
        banks.push(bank);
        regs.push(reg);
    }

    let op = unsafe { heap.begin_execution() }.unwrap();

    // Allocate 6,400 live 4 KiB objects (~26 MiB live > 16 MiB min_heap_size!) so MemBalancer
    // must grow the dynamic heap above 16 MiB without OOMing.
    for (bank_idx, bank) in banks.iter().enumerate() {
        let slots = unsafe { &mut *bank.slots.get() };
        for (slot_idx, slot) in slots.iter_mut().enumerate() {
            let obj = unsafe {
                heap.alloc_object_with_scan_uninit(TypeIndex::from_raw(300), 500, ScanKind::Leaf)
            }
            .expect("dynamic heap should grow above 16 MiB min");
            let marker = ((bank_idx as u64) << 32) | (slot_idx as u64);
            unsafe {
                let w = obj.as_ptr().cast::<u64>();
                w.write(marker);
                w.add(499).write(!marker);
            }
            *slot = obj.as_ptr() as usize as u64;
        }
    }

    // Trigger an explicit collection and verify every single one of the 6,400 rooted objects.
    assert!(unsafe { heap.collect_garbage() });

    for (bank_idx, bank) in banks.iter().enumerate() {
        let slots = unsafe { &*bank.slots.get() };
        for (slot_idx, &raw) in slots.iter().enumerate() {
            assert_eq!(raw & 0b111, 0);
            assert_ne!(raw, 0);
            let marker = ((bank_idx as u64) << 32) | (slot_idx as u64);
            unsafe {
                let w = raw as usize as *const u64;
                assert_eq!(w.read(), marker);
                assert_eq!(w.add(499).read(), !marker);
            }
        }
    }

    // Exercise rapid lock-free `begin_operation` / `safe_point` churn across 4 threads.
    let mut workers = Vec::new();
    for _ in 0..4usize {
        workers.push(gc_init_with_dynamic_bounds(
            &GcConfig::default(),
            16 * 1024 * 1024,
            128 * 1024 * 1024,
        ));
    }
    drop(op);

    std::thread::scope(|s| {
        for (idx, worker_heap) in workers.iter_mut().enumerate() {
            s.spawn(move || {
                for iter in 0..2_000usize {
                    let _session = unsafe { worker_heap.begin_operation() };
                    let p = unsafe {
                        worker_heap
                            .alloc_object_uninit(Intrinsic::Str.type_index(), 4)
                            .expect("worker alloc")
                    };
                    unsafe {
                        p.as_ptr().cast::<u64>().write((idx * 10_000 + iter) as u64);
                    }
                    worker_heap.safe_point();
                }
            });
        }
    });

    let stats = gc_stats();
    assert!(stats.total_gc_count >= 1);
    assert!(stats.objects_leaf_skipped >= 6_400);
    assert!(stats.bytes_allocated_small > 20 * 1024 * 1024);
    assert!(stats.heap_total_bytes >= 16 * 1024 * 1024);

    drop(regs);
    drop(banks);
}
