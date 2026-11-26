#![cfg(all(target_arch = "x86_64", unix))]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gc::{
    GcConfig, GcPlan, Heap, NessaSlot, ObjectHeader, PayloadRole, RootRegistration, ScanKind,
    SideLogBitLayout, current_gc_is_exhaustive, gc_init, side_log_bit_layout,
};
use jit::{
    CompilationInput, CompileConstant, FieldStoreFastKind, JitExit, JitExitKind, JitHelpers,
    JitRuntimeCtx, MonomorphicIc, arch,
};
use nsbc::{FuncId, Instruction, Opcode, Reg};
use runtime::{GP_REGISTER_COUNT, TaggedValue, ids};
use type_pool::{Intrinsic, TypeIndex, TypeKind, TypePool};

unsafe fn manual_read_unlogged_bit(layout: SideLogBitLayout, obj_addr: usize) -> u8 {
    let byte_addr = layout.base_addr + (obj_addr >> (layout.log_bytes_in_region + 3));
    let bit_shift = (obj_addr >> layout.log_bytes_in_region) & 7;
    // SAFETY: Caller supplies a live MMTk object reference under StickyImmix.
    let byte = unsafe { *(byte_addr as *const u8) };
    (byte >> bit_shift) & 1
}

struct Harness {
    heap: Heap,
    regs: [u64; GP_REGISTER_COUNT],
    slots: Vec<u64>,
    consts: Vec<u64>,
    gc_req: u8,
    preempt_req: u8,
    aux_started: u8,
    slow_alloc_calls: usize,
    wb_slow_calls: usize,
    last_wb_obj: usize,
    safepoint_calls: usize,
    store_boxed_f64_calls: usize,
    store_field_ic_calls: usize,
    call_builtin_calls: usize,
    /// Extra GC-rooted handles kept alive across nursery churn.
    extra_roots: [u64; 16],
}

unsafe fn unpack_harness<'a>(vm_opaque: *mut c_void) -> (&'a mut JitRuntimeCtx, &'a mut Harness) {
    let rt = unsafe { &mut *vm_opaque.cast::<JitRuntimeCtx>() };
    let h = unsafe { &mut *rt.host_session.cast::<Harness>() };
    (rt, h)
}

unsafe extern "sysv64" fn h_alloc_slots(vm_opaque: *mut c_void, count: u32) -> u32 {
    let (rt, h) = unsafe { unpack_harness(vm_opaque) };
    h.slots.resize(count as usize, TaggedValue::UNIT.raw());
    rt.slots_ptr = h.slots.as_mut_ptr();
    rt.slots_len = h.slots.len();
    0
}

unsafe extern "sysv64" fn h_safepoint(vm_opaque: *mut c_void, _pc: u32) -> u32 {
    let (rt, h) = unsafe { unpack_harness(vm_opaque) };
    h.safepoint_calls += 1;
    h.heap.safe_point();
    rt.slice_safepoints = rt.slice_safepoints.saturating_sub(1);
    if rt.slice_safepoints == 0 {
        rt.slice_safepoints = 2;
    }
    rt.bump_pointer_ptr = h.heap.bump_pointer_ptr();
    rt.stripe_cursor_ptr = h.heap.stripe_cursor_ptr();
    0
}

unsafe extern "sysv64" fn h_alloc_object_fast(
    vm_opaque: *mut c_void,
    dst_reg: u32,
    canon_ty_raw: u32,
    packed_words_and_scan: u32,
) -> u32 {
    let (rt, h) = unsafe { unpack_harness(vm_opaque) };
    h.slow_alloc_calls += 1;
    let words = (packed_words_and_scan & 0xFFFF) as u16;
    let scan_kind = ScanKind::from_bits(packed_words_and_scan >> 16);
    let Some(ptr) = (unsafe {
        h.heap
            .alloc_object_with_scan_uninit(TypeIndex::from_raw(canon_ty_raw), words, scan_kind)
    }) else {
        return JitExitKind::Trap as u32;
    };
    let base = ptr.as_ptr().cast::<u64>();
    for i in 0..usize::from(words) {
        unsafe { base.add(i).write(TaggedValue::UNIT.raw()) };
    }
    h.regs[dst_reg as usize] = ptr.as_ptr() as usize as u64;
    rt.bump_pointer_ptr = h.heap.bump_pointer_ptr();
    rt.stripe_cursor_ptr = h.heap.stripe_cursor_ptr();
    0
}

unsafe extern "sysv64" fn h_write_barrier_slow(vm_opaque: *mut c_void, obj_payload: *mut u8) {
    let (_rt, h) = unsafe { unpack_harness(vm_opaque) };
    h.wb_slow_calls += 1;
    h.last_wb_obj = obj_payload as usize;
    unsafe { h.heap.write_barrier_slow(obj_payload) };
}

unsafe extern "sysv64" fn h_store_boxed_f64(
    vm_opaque: *mut c_void,
    _is_slot: u32,
    _index: u32,
    _f64_bits: u64,
) -> u32 {
    let (_rt, h) = unsafe { unpack_harness(vm_opaque) };
    h.store_boxed_f64_calls += 1;
    0
}

unsafe extern "sysv64" fn h_store_field_ic(
    vm_opaque: *mut c_void,
    _pc: u32,
    _instr_word: u32,
    _ic_ptr: *mut MonomorphicIc,
) -> u32 {
    let (_rt, h) = unsafe { unpack_harness(vm_opaque) };
    h.store_field_ic_calls += 1;
    0
}

unsafe extern "sysv64" fn h_call_builtin(
    vm_opaque: *mut c_void,
    _pc: u32,
    _builtin_id: u32,
    _arg_count: u32,
) -> u32 {
    let (_rt, h) = unsafe { unpack_harness(vm_opaque) };
    h.call_builtin_calls += 1;
    0
}

unsafe extern "sysv64" fn h_unreachable_2(_: *mut c_void, _: u32) -> u32 {
    panic!("unexpected JIT helper call")
}

unsafe extern "sysv64" fn h_unreachable_3(_: *mut c_void, _: u32, _: u32) -> u32 {
    panic!("unexpected JIT helper call")
}

unsafe extern "sysv64" fn h_unreachable_4(_: *mut c_void, _: u32, _: u32, _: u32) -> u32 {
    panic!("unexpected JIT helper call")
}

unsafe extern "sysv64" fn h_unreachable_ic(
    _: *mut c_void,
    _: u32,
    _: u32,
    _: *mut MonomorphicIc,
) -> u32 {
    panic!("unexpected JIT IC helper call")
}

unsafe extern "sysv64" fn h_is_truthy(raw_val: u64) -> u32 {
    u32::from(raw_val == TaggedValue::TRUE.raw())
}

static TEST_HELPERS: JitHelpers = JitHelpers {
    alloc_slots: h_alloc_slots,
    safepoint: h_safepoint,
    numeric_slow: h_unreachable_2,
    cmp_slow: h_unreachable_2,
    is_truthy: h_is_truthy,
    load_const_slow: h_unreachable_3,
    type_op: h_unreachable_3,
    load_field_ic: h_unreachable_ic,
    store_field_ic: h_store_field_ic,
    store_boxed_f64: h_store_boxed_f64,
    step_inline_op: h_unreachable_3,
    alloc_object_fast: h_alloc_object_fast,
    write_barrier_slow: h_write_barrier_slow,
    call_builtin: h_call_builtin,
    call_op: h_unreachable_3,
    call_direct_fast: h_unreachable_4,
};

fn run_emitted(
    buf: &jit::ExecutableBuffer,
    harness: &mut Harness,
    slice_safepoints: u32,
    allow_tier2_loops: bool,
) -> JitExit {
    let layout = side_log_bit_layout();
    let regs_ptr = harness.regs.as_mut_ptr();
    let slots_len = harness.slots.len();
    let slots_ptr = if slots_len == 0 {
        std::ptr::null_mut()
    } else {
        harness.slots.as_mut_ptr()
    };
    let consts_ptr = if harness.consts.is_empty() {
        std::ptr::null()
    } else {
        harness.consts.as_ptr()
    };
    let consts_len = harness.consts.len();
    let gc_req_ptr = &raw const harness.gc_req;
    let preempt_req_ptr = &raw const harness.preempt_req;
    let aux_started_ptr = &raw const harness.aux_started;
    let bump_pointer_ptr = harness.heap.bump_pointer_ptr();
    let stripe_cursor_ptr = harness.heap.stripe_cursor_ptr();
    let host_session = std::ptr::from_mut(harness).cast::<c_void>();

    let mut rt_ctx = JitRuntimeCtx {
        host_session,
        regs_ptr,
        slots_ptr,
        slots_len,
        consts_ptr,
        consts_len,
        gc_requested_ptr: gc_req_ptr,
        preempt_requested_ptr: preempt_req_ptr,
        aux_started_ptr,
        bump_pointer_ptr,
        stripe_cursor_ptr,
        side_log_bit_base: layout.base_addr,
        slice_safepoints,
        has_other_ready: 0,
        allow_tier_up: 0,
        allow_tier2_loops: u8::from(allow_tier2_loops),
        _pad: 0,
    };

    let mut exit = JitExit::default();
    let entry: jit::JitEntryFn = unsafe { std::mem::transmute(buf.as_ptr()) };
    unsafe {
        entry(
            std::ptr::from_mut(&mut rt_ctx).cast::<c_void>(),
            rt_ctx.regs_ptr,
            0,
            std::ptr::from_mut(&mut exit),
        );
    }
    exit
}

/// Allocate short-lived nursery objects until StickyImmix triggers a real minor (nursery) GC.
fn trigger_nursery_gc(heap: &mut Heap, nursery_gc_flag: &AtomicBool) {
    nursery_gc_flag.store(false, Ordering::SeqCst);
    let before = heap.completed_collections();
    for _ in 0..500_000 {
        let _ = unsafe {
            heap.alloc_object_with_scan_uninit(TypeIndex::from_raw(300), 16, ScanKind::Leaf)
        };
        if heap.completed_collections() > before {
            break;
        }
    }
    assert!(
        heap.completed_collections() > before,
        "expected nursery churn to trigger a StickyImmix collection"
    );
}

#[test]
fn jit_sticky_immix_inline_alloc_write_barriers_and_tier2_safepoint() {
    let heap = gc_init(&GcConfig {
        heap_size: 16 * 1024 * 1024,
        plan: GcPlan::StickyImmix,
        gc_threads: 1,
    });

    let layout = side_log_bit_layout();
    assert!(
        layout.enabled,
        "StickyImmix must enable global side log bit"
    );
    assert_eq!(layout.log_bytes_in_region, 3);
    assert_eq!(layout.unlogged_bit_value, 1);

    let mut harness = Box::new(Harness {
        heap,
        regs: [TaggedValue::UNIT.raw(); GP_REGISTER_COUNT],
        slots: Vec::new(),
        consts: Vec::new(),
        gc_req: 0,
        preempt_req: 0,
        aux_started: 0,
        slow_alloc_calls: 0,
        wb_slow_calls: 0,
        last_wb_obj: 0,
        safepoint_calls: 0,
        store_boxed_f64_calls: 0,
        store_field_ic_calls: 0,
        call_builtin_calls: 0,
        extra_roots: [TaggedValue::UNIT.raw(); 16],
    });

    static NURSERY_GC_SEEN: AtomicBool = AtomicBool::new(false);
    static EXHAUSTIVE_GC_SEEN: AtomicBool = AtomicBool::new(false);

    // SAFETY: `harness` stays heap-pinned in its Box until `_root_reg` drops at function end.
    let harness_ptr: *mut Harness = &mut *harness;
    let _root_reg = unsafe {
        RootRegistration::new(harness_ptr.cast(), |ctx, vis| {
            if current_gc_is_exhaustive() {
                EXHAUSTIVE_GC_SEEN.store(true, Ordering::Relaxed);
            } else {
                NURSERY_GC_SEEN.store(true, Ordering::Relaxed);
            }
            let h = &*ctx.cast::<Harness>();
            let regs_base = h.regs.as_ptr();
            for i in 0..GP_REGISTER_COUNT {
                vis(NessaSlot::from_raw_ptr(regs_base.add(i)));
            }
            let extra_base = h.extra_roots.as_ptr();
            for i in 0..h.extra_roots.len() {
                vis(NessaSlot::from_raw_ptr(extra_base.add(i)));
            }
            let slots_base = h.slots.as_ptr();
            for i in 0..h.slots.len() {
                vis(NessaSlot::from_raw_ptr(slots_base.add(i)));
            }
            let consts_base = h.consts.as_ptr();
            for i in 0..h.consts.len() {
                vis(NessaSlot::from_raw_ptr(consts_base.add(i)));
            }
        })
    };

    let _op = unsafe { harness.heap.begin_execution() }.unwrap();

    // Build TypePool with test types:
    let mut tp = TypePool::with_intrinsics();
    let zero_ty = tp.intern_structural(TypeKind::Tuple { elements: vec![] });
    let leaf4_ty = tp.intern_structural(TypeKind::Tuple {
        elements: vec![
            Intrinsic::Bool.type_index(),
            Intrinsic::I32.type_index(),
            Intrinsic::Char.type_index(),
            Intrinsic::U16.type_index(),
        ],
    });
    let tagged3_ty = tp.intern_structural(TypeKind::Tuple {
        elements: vec![
            Intrinsic::I64.type_index(),
            Intrinsic::Str.type_index(),
            Intrinsic::F64.type_index(),
        ],
    });
    let wide12_ty = tp.intern_structural(TypeKind::Tuple {
        elements: vec![Intrinsic::Bool.type_index(); 12],
    });
    let large1024_ty = tp.intern_structural(TypeKind::Tuple {
        elements: vec![Intrinsic::Bool.type_index(); 1024],
    });
    let child_ty = tp.intern_structural(TypeKind::Tuple {
        elements: vec![Intrinsic::I64.type_index(), Intrinsic::I64.type_index()],
    });
    let holder_ty = tp.intern_structural(TypeKind::Tuple {
        elements: vec![Intrinsic::Any.type_index(); 8],
    });
    let list_ty = tp.intern_structural(TypeKind::Tuple {
        elements: vec![
            Intrinsic::U64.type_index(),
            Intrinsic::U64.type_index(),
            Intrinsic::Any.type_index(),
        ],
    });
    let list_buf_ty = tp.intern_structural(TypeKind::Tuple {
        elements: vec![Intrinsic::Any.type_index(); 8],
    });

    let scan_kind_fn = |ct: TypeIndex| -> ScanKind {
        if ct == zero_ty || ct == leaf4_ty || ct == wide12_ty || ct == large1024_ty {
            ScanKind::Leaf
        } else {
            ScanKind::AllTagged
        }
    };

    let mut hotness = 0u64;
    let mut global_deopt = 0u64;
    let mut func_deopt = 0u32;

    // -----------------------------------------------------------------------
    // PHASE 1: Tier-1 Inline Bump-Pointer Allocation (`NewObject`)
    // -----------------------------------------------------------------------
    {
        // Prime the Immix bump allocator with one initial small allocation so cursor < limit.
        let _prime = unsafe { harness.heap.alloc_object(tagged3_ty, 3) }.unwrap();

        for (ty, expected_words, expected_scan, expect_inline) in [
            (zero_ty, 0usize, ScanKind::Leaf, true),
            (leaf4_ty, 4usize, ScanKind::Leaf, true),
            (tagged3_ty, 3usize, ScanKind::AllTagged, true),
            (wide12_ty, 12usize, ScanKind::Leaf, true),
            (large1024_ty, 1024usize, ScanKind::Leaf, false),
        ] {
            let instrs = [
                Instruction::new_object(Reg(0), ty).encode(),
                Instruction::ret(Reg(0)).encode(),
            ];
            let has_scope = |_: usize| true;
            let no_direct = |_: FuncId, _: u8| None;
            let input = CompilationInput {
                func_id: FuncId(1),
                instructions: &instrs,
                constants: &[],
                type_pool: &tp,
                has_scope: &has_scope,
                helpers: &TEST_HELPERS,
                hotness_ptr: &mut hotness,
                global_deopt_ptr: &mut global_deopt,
                func_deopt_ptr: &mut func_deopt,
                guaranteed_slots: 0,
                list_type_raw: None,
                list_buf_type_raw: None,
                fast_list_builtins: false,
                fast_direct_callee_slots: &no_direct,
                side_log_bit: layout,
                object_scan_kind: &scan_kind_fn,
            };
            let emitted = arch::compile_tier1(&input).unwrap();
            let buf = jit::ExecutableBuffer::from_code(&emitted.bytes).unwrap();

            let slow_before = harness.slow_alloc_calls;
            let stripe_before = unsafe { *harness.heap.stripe_cursor_ptr() };
            let cursor_before = unsafe { *harness.heap.bump_pointer_ptr() };

            let exit = run_emitted(&buf, &mut harness, 32_768, false);
            assert_eq!(exit.kind, JitExitKind::Return as u32);
            let obj_ptr = exit.value as usize as *mut u8;
            assert!(!obj_ptr.is_null());
            assert_eq!(obj_ptr as usize & 0b111, 0);

            if expect_inline {
                assert_eq!(
                    harness.slow_alloc_calls, slow_before,
                    "small {expected_words}-word NewObject must use inline bump pointer"
                );
                let cursor_after = unsafe { *harness.heap.bump_pointer_ptr() };
                assert_eq!(
                    cursor_after - cursor_before,
                    ObjectHeader::SIZE + expected_words * 8,
                    "bump pointer must advance by exact object size"
                );
            } else {
                assert_eq!(
                    harness.slow_alloc_calls,
                    slow_before + 1,
                    "large >8192B NewObject must fall back to alloc_object_fast"
                );
            }

            let hdr = unsafe { ObjectHeader::from_payload_ptr(obj_ptr) };
            assert_eq!(hdr.type_index, ty);
            assert_eq!(hdr.payload_role(), Some(PayloadRole::Ordinary));
            assert_eq!(hdr.payload_words(), expected_words);
            assert_eq!(hdr.scan_kind(), expected_scan);
            assert_eq!(hdr.stripe_index(), (stripe_before & 0x3F) as usize);
            assert_eq!(hdr.hash_or_fwd, 0);
            assert_eq!(
                unsafe { *harness.heap.stripe_cursor_ptr() },
                stripe_before.wrapping_add(1)
            );
            for w in 0..expected_words {
                let raw = unsafe { obj_ptr.cast::<u64>().add(w).read() };
                assert_eq!(
                    raw,
                    TaggedValue::UNIT.raw(),
                    "word {w} of {expected_words}-word object must be UNIT"
                );
            }
        }

        // Exhaust multiple 32 KiB Immix blocks via inline NewObject loop (2000 * 40B = 80 KiB)
        // and verify slow-path fallback + GC survival.
        let instrs = [
            Instruction::new_object(Reg(0), tagged3_ty).encode(),
            Instruction::ret(Reg(0)).encode(),
        ];
        let has_scope = |_: usize| true;
        let no_direct = |_: FuncId, _: u8| None;
        let input = CompilationInput {
            func_id: FuncId(2),
            instructions: &instrs,
            constants: &[],
            type_pool: &tp,
            has_scope: &has_scope,
            helpers: &TEST_HELPERS,
            hotness_ptr: &mut hotness,
            global_deopt_ptr: &mut global_deopt,
            func_deopt_ptr: &mut func_deopt,
            guaranteed_slots: 0,
            list_type_raw: None,
            list_buf_type_raw: None,
            fast_list_builtins: false,
            fast_direct_callee_slots: &no_direct,
            side_log_bit: layout,
            object_scan_kind: &scan_kind_fn,
        };
        let emitted = arch::compile_tier1(&input).unwrap();
        let buf = jit::ExecutableBuffer::from_code(&emitted.bytes).unwrap();
        let slow_before = harness.slow_alloc_calls;
        for i in 0..2000usize {
            let exit = run_emitted(&buf, &mut harness, 32_768, false);
            assert_eq!(exit.kind, JitExitKind::Return as u32);
            if i == 1999 {
                let ptr = exit.value as usize as *mut u64;
                unsafe { ptr.write(TaggedValue::from_i64(0x12345).raw()) };
                harness.extra_roots[0] = exit.value;
            }
        }
        assert!(
            harness.slow_alloc_calls > slow_before,
            "allocating 80 KiB must exhaust Immix blocks and invoke alloc_object_fast slow path"
        );
        assert!(
            harness.slow_alloc_calls - slow_before < 100,
            "vast majority of 2000 allocations must stay on inline bump-pointer fast path (slow={})",
            harness.slow_alloc_calls - slow_before
        );
        // Survive full GC (Immix defrag / StickyImmix major collection).
        assert!(unsafe { harness.heap.collect_garbage() });
        let survived = harness.extra_roots[0] as usize as *const u64;
        assert_eq!(unsafe { *survived }, TaggedValue::from_i64(0x12345).raw());
        harness.extra_roots[0] = TaggedValue::UNIT.raw();
    }

    // -----------------------------------------------------------------------
    // PHASE 2: Tier-1 Inline Write Barrier (`StoreField`) under StickyImmix
    // -----------------------------------------------------------------------
    {
        let store_instrs = [
            Instruction::store_field(Reg(0), 0, Reg(1)).encode(),
            Instruction::return_unit().encode(),
        ];
        let has_scope = |_: usize| true;
        let no_direct = |_: FuncId, _: u8| None;

        // Verify disabled barrier emits zero barrier instructions (strictly smaller code).
        let disabled_layout = SideLogBitLayout {
            enabled: false,
            ..layout
        };
        let emitted_disabled = arch::compile_tier1(&CompilationInput {
            func_id: FuncId(3),
            instructions: &store_instrs,
            constants: &[],
            type_pool: &tp,
            has_scope: &has_scope,
            helpers: &TEST_HELPERS,
            hotness_ptr: &mut hotness,
            global_deopt_ptr: &mut global_deopt,
            func_deopt_ptr: &mut func_deopt,
            guaranteed_slots: 0,
            list_type_raw: None,
            list_buf_type_raw: None,
            fast_list_builtins: false,
            fast_direct_callee_slots: &no_direct,
            side_log_bit: disabled_layout,
            object_scan_kind: &scan_kind_fn,
        })
        .unwrap();

        let mut emitted_enabled = arch::compile_tier1(&CompilationInput {
            func_id: FuncId(4),
            instructions: &store_instrs,
            constants: &[],
            type_pool: &tp,
            has_scope: &has_scope,
            helpers: &TEST_HELPERS,
            hotness_ptr: &mut hotness,
            global_deopt_ptr: &mut global_deopt,
            func_deopt_ptr: &mut func_deopt,
            guaranteed_slots: 0,
            list_type_raw: None,
            list_buf_type_raw: None,
            fast_list_builtins: false,
            fast_direct_callee_slots: &no_direct,
            side_log_bit: layout,
            object_scan_kind: &scan_kind_fn,
        })
        .unwrap();
        assert!(
            emitted_disabled.bytes.len() < emitted_enabled.bytes.len(),
            "disabled write barrier must emit zero barrier instructions"
        );
        let store_buf = jit::ExecutableBuffer::from_code(&emitted_enabled.bytes).unwrap();

        // Allocate 6 holders and promote them ALL to mature so each has unlogged bit == 1.
        for i in 0..6usize {
            let p = unsafe { harness.heap.alloc_object(holder_ty, 8) }.unwrap();
            harness.extra_roots[i] = p.as_ptr() as usize as u64;
        }
        assert!(unsafe { harness.heap.collect_garbage() });
        for i in 0..6usize {
            assert_eq!(
                unsafe { manual_read_unlogged_bit(layout, harness.extra_roots[i] as usize) },
                1,
                "holder[{i}] must be mature & unlogged (1) after collection"
            );
        }

        let set_ic = |ics: &mut [MonomorphicIc], kind: FieldStoreFastKind, expected_val: u32| {
            ics[0] = MonomorphicIc {
                receiver_type: holder_ty.as_u32(),
                expected_gc_meta_masked: 8 << 3,
                fast_kind: kind as u32,
                expected_val_type: expected_val,
            };
        };

        // 2a. Immediate-only kinds on unlogged mature holder[0]: ZERO write-barrier calls!
        harness.wb_slow_calls = 0;
        harness.store_field_ic_calls = 0;
        for (kind, val) in [
            (
                FieldStoreFastKind::SmallI64,
                TaggedValue::from_i64(77).raw(),
            ),
            (FieldStoreFastKind::Bool, TaggedValue::TRUE.raw()),
            (
                FieldStoreFastKind::OptionalSmallI64,
                TaggedValue::NULL.raw(),
            ),
            (
                FieldStoreFastKind::OptionalSmallI64,
                TaggedValue::from_i64(-5).raw(),
            ),
            (
                FieldStoreFastKind::Usize,
                TaggedValue::try_from_usize(99).unwrap().raw(),
            ),
            (
                FieldStoreFastKind::CanonicalF64,
                TaggedValue::from_f64(1.5).raw(),
            ),
            (
                FieldStoreFastKind::CanonicalF64,
                TaggedValue::from_f64(0.0).raw(),
            ),
            (FieldStoreFastKind::OptionalNominal, TaggedValue::NULL.raw()),
            (FieldStoreFastKind::Any, TaggedValue::from_i64(123).raw()),
        ] {
            set_ic(
                emitted_enabled.ics.as_mut().get_mut(),
                kind,
                child_ty.as_u32(),
            );
            harness.regs[0] = harness.extra_roots[0];
            harness.regs[1] = val;
            let exit = run_emitted(&store_buf, &mut harness, 32_768, false);
            assert_eq!(exit.kind, JitExitKind::Return as u32);
            assert_eq!(
                harness.store_field_ic_calls, 0,
                "must hit inline IC for {kind:?}"
            );
            assert_eq!(
                harness.wb_slow_calls, 0,
                "immediate store for {kind:?} must NOT invoke write barrier slow path"
            );
        }
        assert_eq!(
            unsafe { manual_read_unlogged_bit(layout, harness.extra_roots[0] as usize) },
            1,
            "holder[0] must remain unlogged after immediate-only stores"
        );

        // Helper to allocate a fresh nursery child with unique magic tag.
        let alloc_young_child = |h: &mut Harness, magic: i64| -> u64 {
            let p = unsafe { h.heap.alloc_object(child_ty, 2) }.unwrap();
            assert_eq!(
                unsafe { manual_read_unlogged_bit(layout, p.as_ptr() as usize) },
                0,
                "fresh nursery child must start young (0)"
            );
            unsafe {
                p.as_ptr()
                    .cast::<u64>()
                    .write(TaggedValue::from_i64(magic).raw());
                p.as_ptr()
                    .cast::<u64>()
                    .add(1)
                    .write(TaggedValue::from_i64(magic ^ 0x5555).raw());
            }
            p.as_ptr() as usize as u64
        };

        // 2b. ExactHeapNominal: store young child into mature holder[1] -> triggers barrier ONCE.
        set_ic(
            emitted_enabled.ics.as_mut().get_mut(),
            FieldStoreFastKind::ExactHeapNominal,
            child_ty.as_u32(),
        );
        let child1 = alloc_young_child(&mut harness, 1001);
        harness.regs[0] = harness.extra_roots[1];
        harness.regs[1] = child1;
        let exit = run_emitted(&store_buf, &mut harness, 32_768, false);
        assert_eq!(exit.kind, JitExitKind::Return as u32);
        assert_eq!(harness.store_field_ic_calls, 0);
        assert_eq!(harness.wb_slow_calls, 1);
        assert_eq!(harness.last_wb_obj, harness.extra_roots[1] as usize);
        assert_eq!(
            unsafe { manual_read_unlogged_bit(layout, harness.extra_roots[1] as usize) },
            0,
            "holder[1] must now be logged (0)"
        );
        // Second store into ALREADY-LOGGED holder[1] must NOT invoke write_barrier_slow again!
        let child1b = alloc_young_child(&mut harness, 1002);
        harness.regs[0] = harness.extra_roots[1];
        harness.regs[1] = child1b;
        let _ = run_emitted(&store_buf, &mut harness, 32_768, false);
        assert_eq!(
            harness.wb_slow_calls, 1,
            "already-logged holder must skip slow barrier"
        );

        // 2c. OptionalNominal: store young child into mature holder[2].
        set_ic(
            emitted_enabled.ics.as_mut().get_mut(),
            FieldStoreFastKind::OptionalNominal,
            child_ty.as_u32(),
        );
        let child2 = alloc_young_child(&mut harness, 2002);
        harness.regs[0] = harness.extra_roots[2];
        harness.regs[1] = child2;
        let _ = run_emitted(&store_buf, &mut harness, 32_768, false);
        assert_eq!(harness.store_field_ic_calls, 0);
        assert_eq!(harness.wb_slow_calls, 2);
        assert_eq!(harness.last_wb_obj, harness.extra_roots[2] as usize);

        // 2d. Any: store young child into mature holder[3].
        set_ic(
            emitted_enabled.ics.as_mut().get_mut(),
            FieldStoreFastKind::Any,
            u32::MAX,
        );
        let child3 = alloc_young_child(&mut harness, 3003);
        harness.regs[0] = harness.extra_roots[3];
        harness.regs[1] = child3;
        let _ = run_emitted(&store_buf, &mut harness, 32_768, false);
        assert_eq!(harness.store_field_ic_calls, 0);
        assert_eq!(harness.wb_slow_calls, 3);
        assert_eq!(harness.last_wb_obj, harness.extra_roots[3] as usize);

        // 2e. CanonicalF64: store 1-word nursery-boxed F64 into mature holder[4].
        set_ic(
            emitted_enabled.ics.as_mut().get_mut(),
            FieldStoreFastKind::CanonicalF64,
            u32::MAX,
        );
        const BOXED_F64_BITS: u64 = 0x3f12_3456_789a_bcdf;
        let boxed_f64 =
            unsafe { harness.heap.alloc_object(Intrinsic::F64.type_index(), 1) }.unwrap();
        unsafe { boxed_f64.as_ptr().cast::<u64>().write(BOXED_F64_BITS) };
        harness.regs[0] = harness.extra_roots[4];
        harness.regs[1] = boxed_f64.as_ptr() as usize as u64;
        let _ = run_emitted(&store_buf, &mut harness, 32_768, false);
        assert_eq!(harness.store_field_ic_calls, 0);
        assert_eq!(harness.wb_slow_calls, 4);
        assert_eq!(harness.last_wb_obj, harness.extra_roots[4] as usize);

        // Clear all stack registers so the young children are ONLY reachable from mature holders!
        harness.regs.fill(TaggedValue::UNIT.raw());

        // Trigger a real nursery GC, then a full GC, and verify EVERY child survived intact!
        trigger_nursery_gc(&mut harness.heap, &NURSERY_GC_SEEN);
        assert!(unsafe { harness.heap.collect_garbage() });

        for (holder_idx, expected_magic) in [(1usize, 1002i64), (2, 2002), (3, 3003)] {
            let holder_ptr = harness.extra_roots[holder_idx] as usize as *const u64;
            let child_raw = unsafe { *holder_ptr };
            assert_ne!(child_raw, 0);
            assert_eq!(child_raw & 0b111, 0);
            let child_ptr = child_raw as usize as *const u64;
            assert_eq!(
                unsafe { *child_ptr },
                TaggedValue::from_i64(expected_magic).raw(),
                "young child stored in holder[{holder_idx}] must survive minor + major GC"
            );
            assert_eq!(
                unsafe { *child_ptr.add(1) },
                TaggedValue::from_i64(expected_magic ^ 0x5555).raw()
            );
        }
        let f64_holder_ptr = harness.extra_roots[4] as usize as *const u64;
        let f64_raw = unsafe { *f64_holder_ptr };
        assert_ne!(f64_raw, 0);
        assert_eq!(f64_raw & 0b111, 0);
        let f64_bits_after = unsafe { *(f64_raw as usize as *const u64) };
        assert_eq!(
            f64_bits_after, BOXED_F64_BITS,
            "nursery-boxed F64 stored via CanonicalF64 StoreField IC must survive minor + major GC"
        );
        harness.extra_roots.fill(TaggedValue::UNIT.raw());
    }

    // -----------------------------------------------------------------------
    // PHASE 3: Tier-1 Inline Write Barrier (`LIST_SET`) under StickyImmix
    // -----------------------------------------------------------------------
    {
        let list_set_instrs = [
            Instruction::call_builtin(ids::LIST_SET, 3).encode(),
            Instruction::ret(Reg(0)).encode(),
        ];
        let has_scope = |_: usize| true;
        let no_direct = |_: FuncId, _: u8| None;

        let disabled_layout = SideLogBitLayout {
            enabled: false,
            ..layout
        };
        let emitted_disabled = arch::compile_tier1(&CompilationInput {
            func_id: FuncId(5),
            instructions: &list_set_instrs,
            constants: &[],
            type_pool: &tp,
            has_scope: &has_scope,
            helpers: &TEST_HELPERS,
            hotness_ptr: &mut hotness,
            global_deopt_ptr: &mut global_deopt,
            func_deopt_ptr: &mut func_deopt,
            guaranteed_slots: 0,
            list_type_raw: Some(list_ty.as_u32()),
            list_buf_type_raw: Some(list_buf_ty.as_u32()),
            fast_list_builtins: true,
            fast_direct_callee_slots: &no_direct,
            side_log_bit: disabled_layout,
            object_scan_kind: &scan_kind_fn,
        })
        .unwrap();

        let emitted_enabled = arch::compile_tier1(&CompilationInput {
            func_id: FuncId(6),
            instructions: &list_set_instrs,
            constants: &[],
            type_pool: &tp,
            has_scope: &has_scope,
            helpers: &TEST_HELPERS,
            hotness_ptr: &mut hotness,
            global_deopt_ptr: &mut global_deopt,
            func_deopt_ptr: &mut func_deopt,
            guaranteed_slots: 0,
            list_type_raw: Some(list_ty.as_u32()),
            list_buf_type_raw: Some(list_buf_ty.as_u32()),
            fast_list_builtins: true,
            fast_direct_callee_slots: &no_direct,
            side_log_bit: layout,
            object_scan_kind: &scan_kind_fn,
        })
        .unwrap();
        assert!(
            emitted_disabled.bytes.len() < emitted_enabled.bytes.len(),
            "disabled LIST_SET write barrier must emit zero barrier instructions"
        );
        let list_set_buf = jit::ExecutableBuffer::from_code(&emitted_enabled.bytes).unwrap();

        // Allocate List wrapper (3 words: [len_u_small, cap_u_small, buf_ptr]) and 8-word buffer.
        let list_buf = unsafe { harness.heap.alloc_object(list_buf_ty, 8) }.unwrap();
        for i in 0..8usize {
            unsafe {
                list_buf
                    .as_ptr()
                    .cast::<u64>()
                    .add(i)
                    .write(TaggedValue::UNIT.raw())
            };
        }
        harness.extra_roots[1] = list_buf.as_ptr() as usize as u64;
        let list_wrap = unsafe { harness.heap.alloc_object(list_ty, 3) }.unwrap();
        let len_tagged = (8u64 << 7) | 0x09; // IMM_U_SMALL(8)
        unsafe {
            let w = list_wrap.as_ptr().cast::<u64>();
            w.add(0).write(len_tagged);
            w.add(1).write(len_tagged);
            w.add(2).write(harness.extra_roots[1]);
        }
        harness.extra_roots[0] = list_wrap.as_ptr() as usize as u64;
        harness.extra_roots[1] = TaggedValue::UNIT.raw();

        // Promote both wrapper & buffer to mature.
        assert!(unsafe { harness.heap.collect_garbage() });
        let mature_buf =
            unsafe { *(harness.extra_roots[0] as usize as *const u64).add(2) } as usize;
        assert_eq!(
            unsafe { manual_read_unlogged_bit(layout, mature_buf) },
            1,
            "mature ListBuffer must be unlogged (1)"
        );

        harness.wb_slow_calls = 0;
        harness.call_builtin_calls = 0;

        // Immediate store at non-zero index 5: must NOT fire write barrier.
        harness.regs[0] = harness.extra_roots[0];
        harness.regs[1] = TaggedValue::from_i64(5).raw();
        harness.regs[2] = TaggedValue::from_i64(555).raw();
        let exit = run_emitted(&list_set_buf, &mut harness, 32_768, false);
        assert_eq!(exit.kind, JitExitKind::Return as u32);
        assert_eq!(exit.value, TaggedValue::UNIT.raw());
        assert_eq!(
            harness.call_builtin_calls, 0,
            "must hit inline LIST_SET fast path"
        );
        assert_eq!(
            harness.wb_slow_calls, 0,
            "immediate LIST_SET must skip write barrier"
        );
        assert_eq!(
            unsafe { *(mature_buf as *const u64).add(5) },
            TaggedValue::from_i64(555).raw()
        );

        // Young heap child store at non-zero index 5: MUST fire barrier on `mature_buf` base!
        let young_elem = unsafe { harness.heap.alloc_object(child_ty, 2) }.unwrap();
        unsafe {
            young_elem
                .as_ptr()
                .cast::<u64>()
                .write(TaggedValue::from_i64(9009).raw());
            young_elem
                .as_ptr()
                .cast::<u64>()
                .add(1)
                .write(TaggedValue::from_i64(9010).raw());
        }
        harness.regs[0] = harness.extra_roots[0];
        harness.regs[1] = TaggedValue::from_i64(5).raw();
        harness.regs[2] = young_elem.as_ptr() as usize as u64;
        let exit = run_emitted(&list_set_buf, &mut harness, 32_768, false);
        assert_eq!(exit.kind, JitExitKind::Return as u32);
        assert_eq!(exit.value, TaggedValue::UNIT.raw());
        assert_eq!(harness.call_builtin_calls, 0);
        assert_eq!(harness.wb_slow_calls, 1);
        assert_eq!(
            harness.last_wb_obj, mature_buf,
            "LIST_SET write barrier must pass list_buffer_payload base, NOT &buffer[index]!"
        );

        // Clear regs so `young_elem` is ONLY reachable via mature `list_buffer[5]`.
        harness.regs.fill(TaggedValue::UNIT.raw());
        trigger_nursery_gc(&mut harness.heap, &NURSERY_GC_SEEN);
        assert!(unsafe { harness.heap.collect_garbage() });

        let survived_buf =
            unsafe { *(harness.extra_roots[0] as usize as *const u64).add(2) } as usize;
        let elem_raw = unsafe { *(survived_buf as *const u64).add(5) };
        assert_ne!(elem_raw, 0);
        assert_eq!(elem_raw & 0b111, 0);
        let elem_ptr = elem_raw as usize as *const u64;
        assert_eq!(unsafe { *elem_ptr }, TaggedValue::from_i64(9009).raw());
        assert_eq!(
            unsafe { *elem_ptr.add(1) },
            TaggedValue::from_i64(9010).raw()
        );
        harness.extra_roots.fill(TaggedValue::UNIT.raw());
    }

    // -----------------------------------------------------------------------
    // PHASE 4: Tier-2 Cold Safepoint Stub Liveness & Tightened Safepoint Poll
    // -----------------------------------------------------------------------
    {
        const UNCOMPRESSIBLE_F64_BITS: u64 = 0x3f12_3456_789a_bcdf;
        let boxed_const =
            unsafe { harness.heap.alloc_object(Intrinsic::F64.type_index(), 1) }.unwrap();
        unsafe {
            boxed_const
                .as_ptr()
                .cast::<u64>()
                .write(UNCOMPRESSIBLE_F64_BITS)
        };
        harness.consts = vec![boxed_const.as_ptr() as usize as u64];
        let compile_consts = [CompileConstant::HeapObject {
            f64_bits: Some(UNCOMPRESSIBLE_F64_BITS),
        }];

        // Loop with live i64 counter (r0) and accumulator (slot 0), PLUS dead f64 reg (r5)
        // and dead f64 slot (slot 1) overwritten before Safepoint and never read after.
        let instrs = [
            Instruction::allocate_slots(2).encode(),     // 0
            Instruction::load_imm(Reg(0), 0).encode(),   // 1: i = 0
            Instruction::store_slot(0, Reg(0)).encode(), // 2: slot[0] = sum = 0
            Instruction::load_const(Reg(1), 0).encode(), // 3: uncompressible f64
            Instruction::store_slot(1, Reg(1)).encode(), // 4: slot[1] = f64
            Instruction::load_imm(Reg(2), 10).encode(),  // 5: limit = 10
            Instruction::load_imm(Reg(3), 1).encode(),   // 6: step = 1
            // Loop header (pc = 7)
            Instruction::r_type(Opcode::CmpLt, Reg(4), Reg(0), Reg(2)).encode(), // 7: r4 = i < 10
            Instruction::jmp_if_not(Reg(4), 9).encode(),                         // 8: -> 17
            Instruction::load_const(Reg(5), 0).encode(),                         // 9: dead f64 reg
            Instruction::store_slot(1, Reg(5)).encode(), // 10: dead f64 slot
            Instruction::safepoint().encode(),           // 11: resume_pc = 12
            Instruction::load_slot(Reg(6), 0).encode(),  // 12: sum
            Instruction::add(Reg(6), Reg(6), Reg(0)).encode(), // 13: sum += i
            Instruction::store_slot(0, Reg(6)).encode(), // 14: slot[0] = sum
            Instruction::add(Reg(0), Reg(0), Reg(3)).encode(), // 15: i += 1
            Instruction::jmp(-9).encode(),               // 16: -> 7
            // Exit (pc = 17)
            Instruction::load_slot(Reg(0), 0).encode(), // 17
            Instruction::ret(Reg(0)).encode(),          // 18
        ];

        let has_scope = |_: usize| true;
        let no_direct = |_: FuncId, _: u8| None;
        let emitted = arch::compile_tier2(&CompilationInput {
            func_id: FuncId(7),
            instructions: &instrs,
            constants: &compile_consts,
            type_pool: &tp,
            has_scope: &has_scope,
            helpers: &TEST_HELPERS,
            hotness_ptr: &mut hotness,
            global_deopt_ptr: &mut global_deopt,
            func_deopt_ptr: &mut func_deopt,
            guaranteed_slots: 2,
            list_type_raw: None,
            list_buf_type_raw: None,
            fast_list_builtins: false,
            fast_direct_callee_slots: &no_direct,
            side_log_bit: layout,
            object_scan_kind: &scan_kind_fn,
        })
        .unwrap();
        assert_eq!(
            emitted.specialized_loops, 1,
            "expected Tier-2 to specialize the numeric loop"
        );
        let buf = jit::ExecutableBuffer::from_code(&emitted.bytes).unwrap();

        harness.slots.clear();
        harness.safepoint_calls = 0;
        harness.store_boxed_f64_calls = 0;

        // Run with tiny `slice_safepoints = 2` so the safepoint cold stub fires 5 times!
        let exit = run_emitted(&buf, &mut harness, 2, true);
        assert_eq!(exit.kind, JitExitKind::Return as u32);
        assert_eq!(exit.value, TaggedValue::from_i64(45).raw());
        assert!(
            harness.safepoint_calls >= 4,
            "expected Tier-2 safepoint cold stub to trigger repeatedly, got {}",
            harness.safepoint_calls
        );
        assert_eq!(
            harness.store_boxed_f64_calls, 0,
            "dead f64 register and dead f64 slot must NOT be boxed at Tier-2 safepoint!"
        );
    }

    // Touch static counters so clippy/dead_code stays happy.
    let _ = AtomicUsize::new(usize::from(EXHAUSTIVE_GC_SEEN.load(Ordering::Relaxed)));
}
