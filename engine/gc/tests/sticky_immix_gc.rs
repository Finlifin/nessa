#![cfg(unix)]

use std::sync::atomic::{AtomicBool, Ordering};

use gc::{
    ExternalRcHandle, GcConfig, GcPlan, NessaSlot, ObjectHeader, PayloadRole, RootRegistration,
    ScanKind, SideLogBitLayout, current_gc_is_exhaustive, external_live_bytes, external_rc_bytes,
    external_shell_count, gc_init, gc_stats, side_log_bit_layout,
};
use type_pool::{Intrinsic, TypeIndex};

/// Exact JIT formula for reading the MMTk global side-table unlogged bit.
unsafe fn manual_read_unlogged_bit(layout: SideLogBitLayout, obj_addr: usize) -> u8 {
    let byte_addr = layout.base_addr + (obj_addr >> (layout.log_bytes_in_region + 3));
    let bit_shift = (obj_addr >> layout.log_bytes_in_region) & 7;
    // SAFETY: Caller supplies a live MMTk object reference under StickyImmix.
    let byte = unsafe { *(byte_addr as *const u8) };
    (byte >> bit_shift) & 1
}

#[test]
fn sticky_immix_write_barriers_side_log_bit_scan_kinds_and_external_rc() {
    let mut heap = gc_init(&GcConfig {
        heap_size: 32 * 1024 * 1024,
        plan: GcPlan::StickyImmix,
        gc_threads: 2,
    });

    // Verify SideLogBitLayout descriptor is enabled and matches 64-bit MMTk expectations.
    let layout = side_log_bit_layout();
    assert!(layout.enabled, "StickyImmix must enable side log bit");
    assert_eq!(layout.unlogged_bit_value, 1);
    assert_eq!(layout.log_bytes_in_region, 3);
    assert_ne!(layout.base_addr, 0);
    assert!(!heap.bump_pointer_ptr().is_null());
    assert!(!heap.stripe_cursor_ptr().is_null());

    static SAW_NURSERY_GC: AtomicBool = AtomicBool::new(false);
    static SAW_EXHAUSTIVE_GC: AtomicBool = AtomicBool::new(false);

    // Root table:
    // [0] = old_container (2 words, promoted to mature, mutated with young child)
    // [1] = bulk_container (4 words, mutated via write_barrier_object)
    // [2] = slow_container (2 words, mutated via write_barrier_slow)
    // [3] = leaf_obj (ScanKind::Leaf with fake pointer-like words)
    // [4] = skip_first_obj (ScanKind::SkipFirstWord)
    // [5] = map_buf_obj (ScanKind::MapBuffer, 8 words = 2 buckets of 4 words)
    // [6] = slot2_obj (ScanKind::Slot2Only, 4 words)
    // [7] = slot3_obj (ScanKind::Slot3Only, 4 words)
    // [8] = mature_ext_rc (ExternalRc promoted to mature, later dropped)
    let mut roots: [u64; 9] = [0; 9];

    // SAFETY: `roots` stays pinned on stack until `_reg` drops at function end.
    let _reg = unsafe {
        RootRegistration::new((&raw const roots).cast(), |ctx, vis| {
            if current_gc_is_exhaustive() {
                SAW_EXHAUSTIVE_GC.store(true, Ordering::Relaxed);
            } else {
                SAW_NURSERY_GC.store(true, Ordering::Relaxed);
            }
            let base = ctx.cast::<u64>();
            for i in 0..9usize {
                vis(NessaSlot::from_raw_ptr(base.add(i)));
            }
        })
    };

    let op = unsafe { heap.begin_execution() }.unwrap();

    // 1. Allocate containers and verify young objects start with unlogged bit == 0.
    let old_container = unsafe { heap.alloc_object(TypeIndex::from_raw(200), 2) }.unwrap();
    let old_stripe =
        unsafe { ObjectHeader::from_payload_ptr(old_container.as_ptr()).stripe_index() };
    assert_eq!(
        unsafe { manual_read_unlogged_bit(layout, old_container.as_ptr() as usize) },
        0,
        "newly allocated StickyImmix object must start logged (0)"
    );
    roots[0] = old_container.as_ptr() as usize as u64;

    let bulk_container = unsafe { heap.alloc_object(TypeIndex::from_raw(201), 4) }.unwrap();
    roots[1] = bulk_container.as_ptr() as usize as u64;

    let slow_container = unsafe { heap.alloc_object(TypeIndex::from_raw(202), 2) }.unwrap();
    roots[2] = slow_container.as_ptr() as usize as u64;

    // 2. Allocate ScanKind test objects with aligned bogus pointer patterns in SKIPPED slots.
    //    If GC mistakenly scanned any skipped slot, MMTk would dereference 0xdead_beef_0000 and crash!
    const BOGUS_ALIGNED_PTR: u64 = 0x0000_dead_beef_0000;

    let leaf_obj =
        unsafe { heap.alloc_object_with_scan_uninit(TypeIndex::from_raw(210), 4, ScanKind::Leaf) }
            .unwrap();
    unsafe {
        let w = leaf_obj.as_ptr().cast::<u64>();
        for i in 0..4usize {
            w.add(i).write(BOGUS_ALIGNED_PTR + (i as u64) * 8);
        }
    }
    roots[3] = leaf_obj.as_ptr() as usize as u64;

    let skip_first_obj = unsafe {
        heap.alloc_object_with_scan(TypeIndex::from_raw(211), 3, ScanKind::SkipFirstWord)
    }
    .unwrap();
    unsafe {
        skip_first_obj
            .as_ptr()
            .cast::<u64>()
            .write(BOGUS_ALIGNED_PTR);
    }
    roots[4] = skip_first_obj.as_ptr() as usize as u64;

    let map_buf_obj =
        unsafe { heap.alloc_object_with_scan(TypeIndex::from_raw(212), 8, ScanKind::MapBuffer) }
            .unwrap();
    unsafe {
        let w = map_buf_obj.as_ptr().cast::<u64>();
        // Words 0, 1, 4, 5 are skipped metadata/hash words.
        w.add(0).write(BOGUS_ALIGNED_PTR);
        w.add(1).write(BOGUS_ALIGNED_PTR + 8);
        w.add(4).write(BOGUS_ALIGNED_PTR + 16);
        w.add(5).write(BOGUS_ALIGNED_PTR + 24);
    }
    roots[5] = map_buf_obj.as_ptr() as usize as u64;

    let slot2_obj =
        unsafe { heap.alloc_object_with_scan(TypeIndex::from_raw(213), 4, ScanKind::Slot2Only) }
            .unwrap();
    unsafe {
        let w = slot2_obj.as_ptr().cast::<u64>();
        w.add(0).write(BOGUS_ALIGNED_PTR);
        w.add(1).write(BOGUS_ALIGNED_PTR + 8);
        w.add(3).write(BOGUS_ALIGNED_PTR + 24);
    }
    roots[6] = slot2_obj.as_ptr() as usize as u64;

    let slot3_obj =
        unsafe { heap.alloc_object_with_scan(TypeIndex::from_raw(214), 4, ScanKind::Slot3Only) }
            .unwrap();
    unsafe {
        let w = slot3_obj.as_ptr().cast::<u64>();
        w.add(0).write(BOGUS_ALIGNED_PTR);
        w.add(1).write(BOGUS_ALIGNED_PTR + 8);
        w.add(2).write(BOGUS_ALIGNED_PTR + 16);
    }
    roots[7] = slot3_obj.as_ptr() as usize as u64;

    // 3. Allocate a 1 MiB ExternalRc shell and promote everything to mature generation via full GC.
    let ext_len = 1024 * 1024;
    let ext_handle = ExternalRcHandle::from_slice(&vec![b'Z'; ext_len]).unwrap();
    let ext_shell =
        unsafe { heap.alloc_external_rc(Intrinsic::Str.type_index(), ext_handle, 0, ext_len) }
            .unwrap();
    roots[8] = ext_shell.as_ptr() as usize as u64;

    // Promote all rooted objects to mature generation with an exhaustive GC.
    assert!(unsafe { heap.collect_garbage() });
    assert!(SAW_EXHAUSTIVE_GC.load(Ordering::Relaxed));

    // After surviving GC, promoted StickyImmix objects MUST have unlogged bit == 1
    // and clean low 2 forwarding bits (`hash_or_fwd & 0b11 == 0`).
    for (idx, &root_val) in roots.iter().enumerate().take(3) {
        let addr = root_val as usize;
        assert_eq!(
            unsafe { manual_read_unlogged_bit(layout, addr) },
            layout.unlogged_bit_value,
            "promoted mature object roots[{idx}] must have side unlogged bit == 1"
        );
        let hdr = unsafe { ObjectHeader::from_payload_ptr(addr as *const u8) };
        assert_eq!(
            hdr.hash_or_fwd & 0b11,
            0,
            "forwarding bits must be cleared after GC"
        );
    }
    assert_eq!(
        unsafe { ObjectHeader::from_payload_ptr(roots[0] as usize as *const u8).stripe_index() },
        old_stripe,
        "stripe_index must survive StickyImmix promotion/copy"
    );

    // 4. Allocate YOUNG children and store them into MATURE containers using all 3 barrier APIs!
    let make_tag_str = |h: &mut gc::Heap, marker: u64| -> u64 {
        let s = unsafe { h.alloc_object_uninit(Intrinsic::Str.type_index(), 2) }.unwrap();
        unsafe {
            let w = s.as_ptr().cast::<u64>();
            w.write(8);
            w.add(1).write(marker);
        }
        s.as_ptr() as usize as u64
    };

    let young_a = make_tag_str(&mut heap, 0x1111_2222_3333_4444);
    assert_eq!(
        unsafe { manual_read_unlogged_bit(layout, young_a as usize) },
        0,
        "fresh young child must have unlogged bit == 0"
    );
    unsafe {
        let container = roots[0] as usize as *mut u8;
        let slot = container.cast::<u64>();
        slot.write(young_a);
        heap.write_barrier_post(container, slot, young_a);
        // Verify write_barrier_post logged the mature container (unlogged bit flipped 1 -> 0).
        assert_eq!(
            manual_read_unlogged_bit(layout, container as usize),
            0,
            "write_barrier_post must log mature object (bit 1 -> 0)"
        );
    }

    let young_b = make_tag_str(&mut heap, 0x5555_6666_7777_8888);
    unsafe {
        let container = roots[1] as usize as *mut u8;
        container.cast::<u64>().add(3).write(young_b);
        heap.write_barrier_object(container);
        assert_eq!(manual_read_unlogged_bit(layout, container as usize), 0);
    }

    let young_c = make_tag_str(&mut heap, 0x9999_aaaa_bbbb_cccc);
    unsafe {
        let container = roots[2] as usize as *mut u8;
        container.cast::<u64>().add(1).write(young_c);
        heap.write_barrier_slow(container);
        assert_eq!(manual_read_unlogged_bit(layout, container as usize), 0);
    }

    // Store young children into the scanned slots of the ScanKind objects (+ object barriers!).
    let young_sf = make_tag_str(&mut heap, 0xA1A1_A1A1);
    let young_map_k = make_tag_str(&mut heap, 0xB2B2_B2B2);
    let young_map_v = make_tag_str(&mut heap, 0xC3C3_C3C3);
    let young_s2 = make_tag_str(&mut heap, 0xD4D4_D4D4);
    let young_s3 = make_tag_str(&mut heap, 0xE5E5_E5E5);
    unsafe {
        let sf = roots[4] as usize as *mut u8;
        sf.cast::<u64>().add(1).write(young_sf);
        heap.write_barrier_object(sf);

        let mb = roots[5] as usize as *mut u8;
        mb.cast::<u64>().add(6).write(young_map_k);
        mb.cast::<u64>().add(7).write(young_map_v);
        heap.write_barrier_object(mb);

        let s2 = roots[6] as usize as *mut u8;
        s2.cast::<u64>().add(2).write(young_s2);
        heap.write_barrier_object(s2);

        let s3 = roots[7] as usize as *mut u8;
        s3.cast::<u64>().add(3).write(young_s3);
        heap.write_barrier_object(s3);
    }

    // 5. Churn ~48 MiB of young garbage (> 32 MiB heap) to trigger natural StickyImmix NURSERY GCs!
    let before_minor = gc_stats().minor_gc_count;
    for _ in 0..180_000usize {
        let _garbage =
            unsafe { heap.alloc_object_uninit(Intrinsic::Str.type_index(), 32) }.unwrap();
    }
    let after_churn = gc_stats();
    assert!(
        after_churn.minor_gc_count > before_minor,
        "churn must trigger at least one StickyImmix nursery GC (before={before_minor}, after={})",
        after_churn.minor_gc_count
    );
    assert!(SAW_NURSERY_GC.load(Ordering::Relaxed));

    // 6. Verify EVERY young child stored in a mature object survived the nursery GC(s) intact!
    let read_marker = |container_root: u64, word_idx: usize| -> u64 {
        unsafe {
            let child =
                *((container_root as usize as *const u64).add(word_idx)) as usize as *const u64;
            assert_ne!(child as usize, 0);
            assert_eq!(child.read(), 8);
            child.add(1).read()
        }
    };
    assert_eq!(read_marker(roots[0], 0), 0x1111_2222_3333_4444);
    assert_eq!(read_marker(roots[1], 3), 0x5555_6666_7777_8888);
    assert_eq!(read_marker(roots[2], 1), 0x9999_aaaa_bbbb_cccc);
    assert_eq!(read_marker(roots[4], 1), 0xA1A1_A1A1);
    assert_eq!(read_marker(roots[5], 6), 0xB2B2_B2B2);
    assert_eq!(read_marker(roots[5], 7), 0xC3C3_C3C3);
    assert_eq!(read_marker(roots[6], 2), 0xD4D4_D4D4);
    assert_eq!(read_marker(roots[7], 3), 0xE5E5_E5E5);

    // After nursery GC processed modbuf, mature containers MUST have unlogged bit restored to 1!
    assert_eq!(
        unsafe { manual_read_unlogged_bit(layout, roots[0] as usize) },
        1,
        "ProcessModBuf must restore unlogged bit to 1 after nursery GC"
    );

    // Verify mature ExternalRc shell is still alive and readable.
    let ext_slice = unsafe { external_rc_bytes(roots[8] as usize as *const u8) }.unwrap();
    assert_eq!(ext_slice.len(), ext_len);
    assert_eq!(ext_slice[0], b'Z');

    // 7. Drop the mature ExternalRc shell, run exhaustive GC, and verify full off-heap reclamation.
    unsafe {
        (&raw mut roots[8]).write_volatile(0);
        assert!(heap.collect_garbage());
    }
    assert_eq!(external_live_bytes(), 0);
    assert_eq!(external_shell_count(), 0);

    // Verify telemetry counters & JSON formatting.
    let final_stats = gc_stats();
    assert_eq!(final_stats.plan, "StickyImmix");
    assert!(final_stats.minor_gc_count > 0);
    assert!(final_stats.major_gc_count >= 2);
    assert_eq!(
        final_stats.total_gc_count,
        final_stats.minor_gc_count + final_stats.major_gc_count
    );
    assert!(final_stats.objects_leaf_skipped > 0);
    assert!(final_stats.objects_scanned > 0);
    assert!(final_stats.external_rc_swept >= 1);
    assert!(final_stats.bytes_allocated_small > 0);
    assert!(final_stats.pause_p50_ns <= final_stats.pause_p95_ns);
    assert!(final_stats.pause_p95_ns <= final_stats.pause_p99_ns);
    assert!(final_stats.pause_p99_ns <= final_stats.pause_max_ns);
    let json = final_stats.to_json();
    assert!(json.contains("\"plan\": \"StickyImmix\""));
    assert!(json.contains("\"minor_gc_count\":"));

    // Verify Leaf header & Role survive all collections untouched.
    let leaf_hdr = unsafe { ObjectHeader::from_payload_ptr(roots[3] as usize as *const u8) };
    assert_eq!(leaf_hdr.payload_role(), Some(PayloadRole::Ordinary));
    assert_eq!(leaf_hdr.scan_kind(), ScanKind::Leaf);

    drop(op);
}
