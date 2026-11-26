#![cfg(unix)]

use gc::{
    ExternalRcHandle, GcConfig, GcPlan, NessaSlot, RootRegistration, dump_stats_json_if_configured,
    external_live_bytes, external_shell_count, gc_init, gc_stats,
};
use type_pool::Intrinsic;

#[test]
fn sticky_immix_external_rc_pressure_reclaims_mature_shells_and_dumps_stats_json() {
    // 8 MiB fixed heap -> external pressure threshold = clamp(8 MiB / 2, 2 MiB, 256 MiB) = 4 MiB.
    let mut heap = gc_init(&GcConfig {
        heap_size: 8 * 1024 * 1024,
        plan: GcPlan::StickyImmix,
        gc_threads: 2,
    });

    let mut rooted_shell: u64 = 0;
    let _reg = unsafe {
        RootRegistration::new((&raw const rooted_shell).cast(), |ctx, vis| {
            vis(NessaSlot::from_raw_ptr(ctx.cast::<u64>()));
        })
    };

    let op = unsafe { heap.begin_execution() }.unwrap();

    // 1. Allocate a 3 MiB ExternalRc shell and promote it to mature generation via full GC.
    let mature_len = 3 * 1024 * 1024;
    let h1 = ExternalRcHandle::new_zeroed(mature_len).unwrap();
    let s1 =
        unsafe { heap.alloc_external_rc(Intrinsic::Str.type_index(), h1, 0, mature_len) }.unwrap();
    rooted_shell = s1.as_ptr() as usize as u64;
    assert!(unsafe { heap.collect_garbage() });
    assert_eq!(external_live_bytes(), mature_len);
    assert_eq!(external_shell_count(), 1);

    // 2. Drop the root to the mature 3 MiB shell.
    unsafe { (&raw mut rooted_shell).write_volatile(0) };

    // 3. Allocate 2 x 2.5 MiB temporary shells (5 MiB > 4 MiB pressure threshold) so
    //    `EXTERNAL_GC_NEEDED` trips; calling `safe_point()` MUST trigger an exhaustive GC
    //    that reclaims BOTH the dead mature 3 MiB shell AND the dead young shells!
    for _ in 0..2usize {
        let h = ExternalRcHandle::new_zeroed(2560 * 1024).unwrap();
        let _dead =
            unsafe { heap.alloc_external_rc(Intrinsic::Str.type_index(), h, 0, 2560 * 1024) }
                .unwrap();
    }
    heap.safe_point();

    assert_eq!(
        external_live_bytes(),
        0,
        "external-pressure safe_point under StickyImmix must run exhaustive GC and reclaim mature ExternalRc"
    );
    assert_eq!(external_shell_count(), 0);
    assert!(gc_stats().external_rc_swept >= 3);

    // 4. Verify `dump_stats_json_if_configured` writes valid JSON when `NESSA_GC_STATS_JSON` is set.
    let tmp_path =
        std::env::temp_dir().join(format!("nessa_gc_stats_test_{}.json", std::process::id()));
    // SAFETY: Single-threaded test process; env var is scoped to this test binary.
    unsafe {
        std::env::set_var("NESSA_GC_STATS_JSON", &tmp_path);
    }
    let wrote = dump_stats_json_if_configured().expect("write stats JSON");
    assert!(wrote);
    let content = std::fs::read_to_string(&tmp_path).expect("read stats JSON");
    assert!(content.contains("\"plan\": \"StickyImmix\""));
    assert!(content.contains("\"external_rc_swept\":"));
    let _ = std::fs::remove_file(&tmp_path);
    unsafe {
        std::env::remove_var("NESSA_GC_STATS_JSON");
    }

    drop(op);
}
