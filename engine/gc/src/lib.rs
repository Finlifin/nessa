//! Nessa GC — MMTk-based garbage collector.
//!
//! Integrates the MMTk framework (Memory Management Toolkit) and exposes a
//! `Heap` API for the interpreter, JIT, and runtime.
//!
//! ## Object layout
//!
//! Every managed object has a 16-byte `ObjectHeader` followed by N×8-byte
//! `TaggedValue` payload words.  The `ObjectReference` used by MMTk points
//! to the *payload* start (after the header), matching Nessa's heap pointer
//! convention.

use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};

use type_pool::{Intrinsic, TypeIndex};

#[cfg(unix)]
use mmtk::plan::MutatorContext;
#[cfg(unix)]
use mmtk::scheduler::{GCWork, GCWorker, WorkBucketStage};
#[cfg(unix)]
use mmtk::util::alloc::{AllocationError, AllocatorInfo, BumpPointer};
#[cfg(unix)]
use mmtk::util::copy::*;
#[cfg(unix)]
use mmtk::util::opaque_pointer::*;
#[cfg(unix)]
use mmtk::util::options::{GCTriggerSelector, PlanSelector};
#[cfg(unix)]
use mmtk::util::{Address, ObjectReference};
#[cfg(unix)]
use mmtk::vm::slot::Slot;
#[cfg(unix)]
use mmtk::vm::*;
#[cfg(unix)]
use mmtk::{AllocationSemantics, MMTK, MMTKBuilder, Mutator};

#[cfg(unix)]
use std::ptr::NonNull;
#[cfg(unix)]
use std::sync::atomic::AtomicUsize;
#[cfg(unix)]
use std::sync::{Arc, OnceLock};

mod external_rc;
pub use external_rc::{
    EXTERNAL_RC_SHELL_WORDS, ExternalRcHandle, INLINE_BYTES_THRESHOLD, MAX_EXTERNAL_RC_BYTES,
    external_live_bytes, external_rc_backing_parts, external_rc_bytes, external_rc_clone_view,
    external_shell_count, heap_string_bytes,
};
mod mutators;
pub use mutators::{MutatorAccessError, MutatorSession};
mod roots;
pub use roots::{ConditionalRootCallbacks, RootRegistration, RootScanCallback};
mod stats;
pub use stats::{GcStatsSnapshot, dump_stats_json_if_configured, gc_stats};
mod weak;
pub use weak::WeakObject;
#[cfg(windows)]
mod win_gc;
#[cfg(windows)]
pub use win_gc::{
    Heap, NessaActivePlan, current_gc_is_exhaustive, gc_init, gc_init_with_dynamic_bounds,
    side_log_bit_layout,
};

// ---------------------------------------------------------------------------
// ObjectHeader — 16 bytes before every heap object
// ---------------------------------------------------------------------------

/// Maximum 8-byte payload words addressable by a [`PayloadRole::ByteBuffer`] header (25 bits).
pub const MAX_BYTE_BUFFER_WORDS: usize = 0x1FF_FFFF;

/// Maximum byte capacity of a single [`PayloadRole::ByteBuffer`] allocation (~256 MiB).
pub const MAX_BYTE_BUFFER_BYTES: usize = MAX_BYTE_BUFFER_WORDS * 8;

/// Prefix size (`u64` word count) placed immediately before `ObjectHeader` for [`PayloadRole::LargeTagged`].
pub const LARGE_TAGGED_PREFIX_BYTES: usize = std::mem::size_of::<u64>();

/// Maximum 8-byte `TaggedValue` words in a single [`PayloadRole::LargeTagged`] object (`67,108,864` words = 512 MiB).
pub const MAX_LARGE_TAGGED_WORDS: usize = 1 << 26;

/// Default minimum heap size (64 MiB) for dynamic `MemBalancer` heap sizing.
pub const DEFAULT_MIN_HEAP_SIZE: usize = 64 * 1024 * 1024;

/// Default maximum heap size (1024 MiB) for dynamic `MemBalancer` heap sizing.
pub const DEFAULT_MAX_HEAP_SIZE: usize = 1024 * 1024 * 1024;

/// Default cap on automatically chosen GC worker threads when `gc_threads == 0`.
pub const DEFAULT_MAX_GC_THREADS: usize = 8;

/// VM-selected payload interpretation. Only checked allocators may publish
/// non-default roles; a role is never supplied by source or archive data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum PayloadRole {
    Ordinary = 0,
    ErrorEnvelope = 1,
    ByteBuffer = 2,
    /// Multi-segment/large scanned `TaggedValue` payload with an 8-byte `u64` word-count
    /// prefix immediately preceding `ObjectHeader`, preserving the 6-bit lock `stripe_index`.
    LargeTagged = 3,
    /// 3-word Immix thin shell (`[raw_ptr, offset, byte_len]`) backed by an off-heap
    /// reference-counted [`ExternalRcHandle`].
    ExternalRc = 4,
}

/// Type-directed GC scanning strategy stored in `ObjectHeader::gc_meta` bits `28..=30`
/// (ignored by JIT's `0x003F_FFF8` mask and unused by non-`ByteBuffer` roles).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum ScanKind {
    /// Scan all payload words (default; preserves intrinsic type shortcuts).
    #[default]
    AllTagged = 0,
    /// Leaf object containing zero heap references — skip immediately without reading payload.
    Leaf = 1,
    /// Skip word 0 (e.g., enum discriminant tag) and scan words `1..payload_words`.
    SkipFirstWord = 2,
    /// String-keyed map bucket buffer (stride 4 words: `[state/hash, hash, key, value]`);
    /// scan words `i + 2` and `i + 3` only.
    MapBuffer = 3,
    /// Scan payload word 2 (`payload + 16`) only (e.g., 3-word `List`/`Map`/`Bytes` header).
    Slot2Only = 4,
    /// Scan payload word 3 (`payload + 24`) only.
    Slot3Only = 5,
}

impl ScanKind {
    #[inline]
    pub const fn from_bits(bits: u32) -> Self {
        match bits & 0x7 {
            1 => Self::Leaf,
            2 => Self::SkipFirstWord,
            3 => Self::MapBuffer,
            4 => Self::Slot2Only,
            5 => Self::Slot3Only,
            _ => Self::AllTagged,
        }
    }
}

/// Header stored immediately before every GC-managed heap object's payload (16 bytes).
///
/// ```text
///   Ordinary / ErrorEnvelope / ByteBuffer / ExternalRc:
///     [TypeIndex: u32][gc_meta: u32][hash_or_fwd: u64][payload words...]
///
///   LargeTagged:
///     [payload_words: u64][TypeIndex: u32][gc_meta: u32][hash_or_fwd: u64][payload words...]
/// ```
///
/// `gc_meta` bit layout:
///   - bit  0:     reserved for collector (`win_gc::MARK_BIT` on Windows; free on Unix)
///   - bits 1-2:   reserved for collector (free on Unix when forwarding bits fuse into `hash_or_fwd`)
///   - bits 3-18:  payload word count low 16 bits (unused/0 for `LargeTagged`)
///   - bits 19-21: VM payload role (`0..=4`)
///   - bits 22-27: immutable concurrency stripe index (`0..64`) for `Ordinary`/`ErrorEnvelope`/`LargeTagged`/`ExternalRc`
///   - bits 28-30: [`ScanKind`] (`0..=5`) for non-`ByteBuffer` roles
///   - bits 22-30: high 9 bits of payload word count for `ByteBuffer`
///   - bit  31:    pinned / reserved flag
///
/// `hash_or_fwd`:
///   - Lazy identity hash (0 until hashed, low 2 bits always `0b00`) in normal execution.
///   - Forwarding pointer + fused 2-bit forwarding status (`LOCAL_FORWARDING_BITS_SPEC = in_header(64)`)
///     during moving GC on Unix.
#[repr(C)]
pub struct ObjectHeader {
    pub type_index: TypeIndex,
    pub gc_meta: u32,
    pub hash_or_fwd: u64,
}

impl ObjectHeader {
    pub const SIZE: usize = std::mem::size_of::<Self>();

    /// Construct an `Ordinary` header using an explicit 6-bit stripe index (`0..64`) and [`ScanKind`].
    #[inline(always)]
    pub const fn new_with_stripe_and_scan(
        type_index: TypeIndex,
        payload_words: u16,
        stripe: u32,
        scan_kind: ScanKind,
    ) -> Self {
        Self {
            type_index,
            gc_meta: ((payload_words as u32) << 3)
                | ((stripe & 0x3F) << 22)
                | ((scan_kind as u32) << 28),
            hash_or_fwd: 0,
        }
    }

    /// Construct a default `Ordinary` header (used by standalone tests/fixtures).
    #[inline]
    pub fn new(type_index: TypeIndex, payload_words: u16) -> Self {
        let stripe = (type_index.as_u32() ^ (payload_words as u32)) & 0x3F;
        Self::new_with_stripe_and_scan(type_index, payload_words, stripe, ScanKind::AllTagged)
    }

    #[inline]
    pub fn new_byte_buffer(type_index: TypeIndex, payload_words: usize) -> Option<Self> {
        if payload_words > MAX_BYTE_BUFFER_WORDS {
            return None;
        }
        let low = (payload_words & 0xFFFF) as u32;
        let high = ((payload_words >> 16) & 0x1FF) as u32;
        let gc_meta = (low << 3) | ((PayloadRole::ByteBuffer as u32) << 19) | (high << 22);
        Some(Self {
            type_index,
            gc_meta,
            hash_or_fwd: 0,
        })
    }

    #[inline]
    pub const fn new_large_tagged_with_stripe_and_scan(
        type_index: TypeIndex,
        stripe: u32,
        scan_kind: ScanKind,
    ) -> Self {
        Self {
            type_index,
            gc_meta: ((PayloadRole::LargeTagged as u32) << 19)
                | ((stripe & 0x3F) << 22)
                | ((scan_kind as u32) << 28),
            hash_or_fwd: 0,
        }
    }

    #[inline]
    pub fn new_large_tagged(type_index: TypeIndex) -> Self {
        let stripe = type_index.as_u32() & 0x3F;
        Self::new_large_tagged_with_stripe_and_scan(type_index, stripe, ScanKind::AllTagged)
    }

    /// Immutable concurrency lock-stripe index (`0..64`), preserved across moving GC.
    #[inline]
    pub fn stripe_index(&self) -> usize {
        ((self.gc_meta >> 22) & 0x3F) as usize
    }

    /// Type-directed GC [`ScanKind`] (meaningful for non-`ByteBuffer` roles).
    #[inline]
    pub fn scan_kind(&self) -> ScanKind {
        ScanKind::from_bits(self.gc_meta >> 28)
    }

    /// Update the [`ScanKind`] bits (`28..=30`) on a non-`ByteBuffer` header.
    #[inline]
    pub fn set_scan_kind(&mut self, scan_kind: ScanKind) {
        debug_assert_ne!(
            self.payload_role(),
            Some(PayloadRole::ByteBuffer),
            "ByteBuffer uses gc_meta bits 22..=30 for 25-bit length"
        );
        self.gc_meta = (self.gc_meta & !(0x7 << 28)) | ((scan_kind as u32) << 28);
    }

    #[inline]
    pub fn payload_role(&self) -> Option<PayloadRole> {
        match (self.gc_meta >> 19) & 7 {
            0 => Some(PayloadRole::Ordinary),
            1 => Some(PayloadRole::ErrorEnvelope),
            2 => Some(PayloadRole::ByteBuffer),
            3 => Some(PayloadRole::LargeTagged),
            4 => Some(PayloadRole::ExternalRc),
            _ => None,
        }
    }

    /// Returns `true` for standard `TaggedValue`-slot payloads (`Ordinary` and `LargeTagged`).
    #[inline]
    pub fn is_ordinary(&self) -> bool {
        matches!(
            self.payload_role(),
            Some(PayloadRole::Ordinary | PayloadRole::LargeTagged)
        )
    }

    /// Byte distance from the start of the MMTk allocation to the payload start.
    #[inline]
    pub fn header_offset(&self) -> usize {
        if self.payload_role() == Some(PayloadRole::LargeTagged) {
            Self::SIZE + LARGE_TAGGED_PREFIX_BYTES
        } else {
            Self::SIZE
        }
    }

    #[inline]
    pub fn payload_words(&self) -> usize {
        match self.payload_role() {
            Some(PayloadRole::ByteBuffer) => {
                let low = ((self.gc_meta >> 3) & 0xFFFF) as usize;
                let high = ((self.gc_meta >> 22) & 0x1FF) as usize;
                low | (high << 16)
            }
            Some(PayloadRole::LargeTagged) => {
                // SAFETY: Every `LargeTagged` header is allocated with an initialized
                // 8-byte `u64` word-count prefix immediately preceding `ObjectHeader`.
                unsafe { *((self as *const Self as *const u64).sub(1)) as usize }
            }
            _ => ((self.gc_meta >> 3) & 0xFFFF) as usize,
        }
    }

    #[inline]
    pub fn object_size(&self) -> usize {
        self.header_offset() + self.payload_words() * 8
    }

    /// # Safety
    /// `payload_ptr` must point to a valid payload from `Heap::alloc_object`.
    #[inline]
    pub unsafe fn from_payload_ptr(payload_ptr: *const u8) -> &'static ObjectHeader {
        unsafe { &*(payload_ptr.sub(Self::SIZE) as *const ObjectHeader) }
    }

    /// # Safety
    /// Same as `from_payload_ptr`.
    #[inline]
    pub unsafe fn from_payload_ptr_mut(payload_ptr: *mut u8) -> &'static mut ObjectHeader {
        unsafe { &mut *(payload_ptr.sub(Self::SIZE) as *mut ObjectHeader) }
    }
}

/// Visit every managed `TaggedValue` slot address inside an initialized heap object payload.
///
/// Returns `true` if the object was skipped as a leaf (zero pointer slots possible),
/// or `false` if its slots were visited.
///
/// Shared across the Unix MMTk collector and the Windows STW mark-sweep collector.
#[inline]
pub(crate) fn visit_payload_reference_slots(
    payload_addr: usize,
    header: &ObjectHeader,
    mut visit: impl FnMut(usize),
) -> bool {
    match header.payload_role() {
        Some(PayloadRole::ErrorEnvelope) => {
            assert_eq!(
                header.payload_words(),
                3,
                "invalid Error envelope allocation"
            );
            visit(payload_addr + 16);
            return false;
        }
        Some(PayloadRole::ByteBuffer | PayloadRole::ExternalRc) => {
            // Raw byte buffers and off-heap RC shells never contain managed reference slots.
            return true;
        }
        Some(PayloadRole::Ordinary | PayloadRole::LargeTagged) => {}
        None => panic!("invalid VM payload role"),
    }

    match header.scan_kind() {
        ScanKind::Leaf => return true,
        ScanKind::Slot2Only => {
            if header.payload_words() > 2 {
                visit(payload_addr + 16);
            }
            return false;
        }
        ScanKind::Slot3Only => {
            if header.payload_words() > 3 {
                visit(payload_addr + 24);
            }
            return false;
        }
        ScanKind::MapBuffer => {
            let words = header.payload_words();
            let mut i = 0usize;
            while i + 3 < words {
                visit(payload_addr + (i + 2) * 8);
                visit(payload_addr + (i + 3) * 8);
                i += 4;
            }
            return false;
        }
        ScanKind::SkipFirstWord => {
            let words = header.payload_words();
            for i in 1..words {
                visit(payload_addr + i * 8);
            }
            return false;
        }
        ScanKind::AllTagged => {}
    }

    let first_reference_word = if header.type_index.as_u32() <= Intrinsic::F64 as u32
        || header.type_index == Intrinsic::Str.type_index()
        || header.type_index == Intrinsic::Continuation.type_index()
    {
        return true;
    } else if header.type_index == Intrinsic::Closure.type_index() {
        2
    } else {
        0
    };
    for i in first_reference_word..header.payload_words() {
        visit(payload_addr + i * 8);
    }
    false
}

// ---------------------------------------------------------------------------
// SideLogBitLayout — JIT-visible descriptor for MMTk global side unlogged bit
// ---------------------------------------------------------------------------

/// Descriptor for the MMTk global side-table unlogged bit used by generational
/// object write barriers (`StickyImmix`).
///
/// For any managed object payload address `obj_addr` (8-byte aligned):
/// - `meta_byte_addr = base_addr + (obj_addr >> (log_bytes_in_region + 3))`
/// - `bit_shift = (obj_addr >> log_bytes_in_region) & 7`
/// - `is_unlogged = ((*(meta_byte_addr as *const u8) >> bit_shift) & 1) == unlogged_bit_value`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SideLogBitLayout {
    pub base_addr: usize,
    pub log_bytes_in_region: u32,
    pub unlogged_bit_value: u8,
    pub enabled: bool,
}

// ---------------------------------------------------------------------------
// NessaVM — VMBinding marker
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct NessaVM;

#[cfg(unix)]
impl mmtk::vm::VMBinding for NessaVM {
    type VMObjectModel = NessaObjectModel;
    type VMScanning = NessaScanning;
    type VMCollection = NessaCollection;
    type VMActivePlan = NessaActivePlan;
    type VMReferenceGlue = NessaReferenceGlue;
    type VMSlot = NessaSlot;
    type VMMemorySlice = NessaMemorySlice;

    const MIN_ALIGNMENT: usize = 8;
    const MAX_ALIGNMENT: usize = 8;
    const USE_ALLOCATION_OFFSET: bool = false;
    const ALLOC_END_ALIGNMENT: usize = 8;
}

// ---------------------------------------------------------------------------
// NessaSlot — compact 8-byte pointer to a TaggedValue slot
// ---------------------------------------------------------------------------

#[cfg(unix)]
type SlotAddr = Address;
#[cfg(windows)]
type SlotAddr = usize;

/// Low-bit tag set exclusively during root enumeration for non-movable pinning roots.
/// All `TaggedValue` slots are 8-byte aligned, so bit 0 is always 0 for normal tracing slots.
const PINNING_ROOT_TAG: usize = 1;

/// Compact 8-byte slot handle pointing to an aligned `TaggedValue` word.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NessaSlot(pub(crate) SlotAddr);

const _: () = {
    assert!(std::mem::size_of::<NessaSlot>() == std::mem::size_of::<usize>());
};

impl NessaSlot {
    #[cfg(unix)]
    #[inline(always)]
    pub fn from_address(addr: Address) -> Self {
        debug_assert_eq!(addr.as_usize() & PINNING_ROOT_TAG, 0);
        Self(addr)
    }

    #[cfg(windows)]
    #[inline(always)]
    pub fn from_raw_address(addr: usize) -> Self {
        debug_assert_eq!(addr & PINNING_ROOT_TAG, 0);
        Self(addr)
    }

    /// Create a slot from a raw pointer (convenience for root scanning).
    ///
    /// # Safety
    /// The pointer must address a writable, initialized, aligned u64 slot whose
    /// address remains stable until collection completes. Collection must have
    /// exclusive access under the stop-the-world barrier, with no conflicting borrows.
    #[inline(always)]
    pub unsafe fn from_raw_ptr(ptr: *const u64) -> Self {
        let raw = ptr as usize;
        debug_assert_eq!(raw & PINNING_ROOT_TAG, 0, "slot pointer must be aligned");
        #[cfg(unix)]
        let addr = unsafe { Address::from_usize(raw) };
        #[cfg(windows)]
        let addr = raw;
        Self(addr)
    }

    /// Mark a native copied-value root whose object address cannot be updated.
    /// Managed heap edges and ordinary VM roots must remain movable slots.
    ///
    /// # Safety
    /// The pointer is an aligned, initialized slot retained until collection ends.
    /// Its owner keeps every native copy alive only while this pinning root exists.
    #[inline(always)]
    pub unsafe fn from_pinning_root(ptr: *const u64) -> Self {
        let raw = ptr as usize;
        debug_assert_eq!(
            raw & PINNING_ROOT_TAG,
            0,
            "pinning root pointer must be aligned"
        );
        #[cfg(unix)]
        let addr = unsafe { Address::from_usize(raw | PINNING_ROOT_TAG) };
        #[cfg(windows)]
        let addr = raw | PINNING_ROOT_TAG;
        Self(addr)
    }

    #[cfg_attr(windows, allow(dead_code))]
    #[inline(always)]
    pub(crate) fn is_pinning_root(self) -> bool {
        #[cfg(unix)]
        let raw = self.0.as_usize();
        #[cfg(windows)]
        let raw = self.0;
        (raw & PINNING_ROOT_TAG) != 0
    }

    #[inline(always)]
    pub(crate) fn untagged(self) -> Self {
        #[cfg(unix)]
        {
            Self(unsafe { Address::from_usize(self.0.as_usize() & !PINNING_ROOT_TAG) })
        }
        #[cfg(windows)]
        {
            Self(self.0 & !PINNING_ROOT_TAG)
        }
    }
}

// SAFETY: collector work owns access to these stable slots while all mutators
// are stopped; sending the slot does not permit unsynchronized mutator access.
unsafe impl Send for NessaSlot {}

#[cfg(unix)]
impl Slot for NessaSlot {
    #[inline(always)]
    fn load(&self) -> Option<ObjectReference> {
        debug_assert!(!self.is_pinning_root());
        let raw: usize = unsafe { self.0.load::<usize>() };
        // tag == 000 && non-null → heap pointer
        if (raw & 0b111) == 0 && raw != 0 {
            ObjectReference::from_raw_address(unsafe { Address::from_usize(raw) })
        } else {
            None
        }
    }

    #[inline(always)]
    fn store(&self, object: ObjectReference) {
        debug_assert!(!self.is_pinning_root());
        unsafe { self.0.store::<usize>(object.to_raw_address().as_usize()) };
    }
}

// ---------------------------------------------------------------------------
// Unix MMTk VMBinding & Heap implementation
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod unix_mmtk {
    use super::*;
    use std::sync::Mutex;
    use std::time::Instant;

    const ROOT_PACKET_CAPACITY: usize = 4096;
    const SMALL_BYTES_FLUSH_THRESHOLD: u64 = 64 * 1024;

    const _: () = {
        assert!(std::mem::size_of::<BumpPointer>() == 2 * std::mem::size_of::<usize>());
        assert!(std::mem::offset_of!(BumpPointer, cursor) == 0);
        assert!(std::mem::offset_of!(BumpPointer, limit) == std::mem::size_of::<usize>());
    };

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    pub struct NessaMemorySlice {
        owner: Option<ObjectReference>,
        start: Address,
        len_bytes: usize,
    }

    impl NessaMemorySlice {
        /// Create a memory slice with an optional enclosing managed [`ObjectReference`].
        ///
        /// Supplying `owner` allows generational plans like `StickyImmix` to check
        /// nursery membership accurately instead of conservatively logging every slice.
        pub fn new(owner: Option<ObjectReference>, start: Address, len_bytes: usize) -> Self {
            Self {
                owner,
                start,
                len_bytes,
            }
        }
    }

    pub struct NessaSlotIterator {
        cursor: Address,
        limit: Address,
    }

    impl Iterator for NessaSlotIterator {
        type Item = NessaSlot;
        fn next(&mut self) -> Option<Self::Item> {
            if self.cursor >= self.limit {
                return None;
            }
            let slot = NessaSlot::from_address(self.cursor);
            self.cursor += 8usize;
            Some(slot)
        }
    }

    impl mmtk::vm::slot::MemorySlice for NessaMemorySlice {
        type SlotType = NessaSlot;
        type SlotIterator = NessaSlotIterator;

        fn iter_slots(&self) -> Self::SlotIterator {
            NessaSlotIterator {
                cursor: self.start,
                limit: self.start + self.len_bytes,
            }
        }
        fn object(&self) -> Option<ObjectReference> {
            self.owner
        }
        fn start(&self) -> Address {
            self.start
        }
        fn bytes(&self) -> usize {
            self.len_bytes
        }
        fn copy(src: &Self, tgt: &Self) {
            debug_assert_eq!(src.len_bytes, tgt.len_bytes);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src.start.to_ptr::<u8>(),
                    tgt.start.to_mut_ptr::<u8>(),
                    src.len_bytes,
                );
            }
        }
    }

    pub struct NessaObjectModel;

    impl ObjectModel<NessaVM> for NessaObjectModel {
        const GLOBAL_LOG_BIT_SPEC: VMGlobalLogBitSpec = VMGlobalLogBitSpec::side_first();
        // Forwarding pointer sits in `hash_or_fwd` (byte 8 = bit 64).
        // Forwarding status bits fuse into bits 0..=1 of `hash_or_fwd` (bit 64), allowing
        // MMTk `forward_object` to commit pointer + state in a single atomic store.
        const LOCAL_FORWARDING_POINTER_SPEC: VMLocalForwardingPointerSpec =
            VMLocalForwardingPointerSpec::in_header(64);
        const LOCAL_FORWARDING_BITS_SPEC: VMLocalForwardingBitsSpec =
            VMLocalForwardingBitsSpec::in_header(64);
        const LOCAL_MARK_BIT_SPEC: VMLocalMarkBitSpec = VMLocalMarkBitSpec::side_first();
        const LOCAL_LOS_MARK_NURSERY_SPEC: VMLocalLOSMarkNurserySpec =
            VMLocalLOSMarkNurserySpec::side_after(Self::LOCAL_MARK_BIT_SPEC.as_spec());

        const VM_WORST_CASE_COPY_EXPANSION: f64 = 1.0;
        const OBJECT_REF_OFFSET_LOWER_BOUND: isize = ObjectHeader::SIZE as isize;
        const UNIFIED_OBJECT_REFERENCE_ADDRESS: bool = false;

        fn copy(
            from: ObjectReference,
            semantics: CopySemantics,
            copy_context: &mut GCWorkerCopyContext<NessaVM>,
        ) -> ObjectReference {
            // SAFETY: `from` is a live object reference whose `ObjectHeader` sits at `from - 16`.
            let header: &ObjectHeader =
                unsafe { &*(Self::ref_to_header(from).to_ptr::<ObjectHeader>()) };
            let obj_start = Self::ref_to_object_start(from);
            let hdr_offset = header.header_offset();
            let total_size = header.object_size();

            let dst = copy_context.alloc_copy(from, total_size, 8, 0, semantics);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    obj_start.to_ptr::<u8>(),
                    dst.to_mut_ptr::<u8>(),
                    total_size,
                );
            }
            let new_objref =
                unsafe { ObjectReference::from_raw_address_unchecked(dst + hdr_offset) };
            copy_context.post_copy(new_objref, total_size, semantics);
            new_objref
        }

        fn copy_to(from: ObjectReference, to: ObjectReference, _region: Address) -> Address {
            let size = Self::get_current_size(from);
            let src = Self::ref_to_object_start(from);
            let dst = Self::ref_to_object_start(to);
            unsafe {
                std::ptr::copy_nonoverlapping(src.to_ptr::<u8>(), dst.to_mut_ptr::<u8>(), size);
            }
            dst + size
        }

        fn get_reference_when_copied_to(from: ObjectReference, to: Address) -> ObjectReference {
            // SAFETY: `from` is a live object reference whose `ObjectHeader` sits at `from - 16`.
            let header: &ObjectHeader =
                unsafe { &*(Self::ref_to_header(from).to_ptr::<ObjectHeader>()) };
            unsafe { ObjectReference::from_raw_address_unchecked(to + header.header_offset()) }
        }

        fn get_current_size(object: ObjectReference) -> usize {
            // SAFETY: `object` is a live reference with `ObjectHeader` at `object - 16`.
            let header: &ObjectHeader =
                unsafe { &*(Self::ref_to_header(object).to_ptr::<ObjectHeader>()) };
            header.object_size()
        }

        fn get_size_when_copied(object: ObjectReference) -> usize {
            Self::get_current_size(object)
        }

        fn get_align_when_copied(_object: ObjectReference) -> usize {
            8
        }

        fn get_align_offset_when_copied(_object: ObjectReference) -> usize {
            0
        }

        fn get_type_descriptor(_reference: ObjectReference) -> &'static [i8] {
            &[]
        }

        fn ref_to_object_start(object: ObjectReference) -> Address {
            let hdr_addr = object.to_raw_address() - ObjectHeader::SIZE;
            // SAFETY: `hdr_addr` points to the aligned `ObjectHeader` immediately before `object`.
            let hdr: &ObjectHeader = unsafe { &*(hdr_addr.to_ptr::<ObjectHeader>()) };
            if hdr.payload_role() == Some(PayloadRole::LargeTagged) {
                hdr_addr - LARGE_TAGGED_PREFIX_BYTES
            } else {
                hdr_addr
            }
        }

        fn ref_to_header(object: ObjectReference) -> Address {
            object.to_raw_address() - ObjectHeader::SIZE
        }

        fn dump_object(object: ObjectReference) {
            let hdr: &ObjectHeader =
                unsafe { &*(Self::ref_to_header(object).to_ptr::<ObjectHeader>()) };
            eprintln!(
                "NessaObj@{}: type={} role={:?} scan={:?} words={} hash_or_fwd={:#x}",
                object.to_raw_address(),
                hdr.type_index.as_u32(),
                hdr.payload_role(),
                hdr.scan_kind(),
                hdr.payload_words(),
                hdr.hash_or_fwd,
            );
        }
    }

    const GLOBAL_LOG_BIT_BASE: usize = {
        let side = NessaObjectModel::GLOBAL_LOG_BIT_SPEC
            .as_spec()
            .extract_side_spec();
        assert!(side.is_global);
        assert!(side.log_num_of_bits == 0);
        assert!(side.is_absolute_offset());
        side.get_absolute_offset().as_usize()
    };

    const GLOBAL_LOG_BIT_LOG_BYTES_IN_REGION: u32 = NessaObjectModel::GLOBAL_LOG_BIT_SPEC
        .as_spec()
        .extract_side_spec()
        .log_bytes_in_region as u32;

    /// Fast inline check of MMTk's global side unlogged bit (`1` = unlogged/mature, `0` = logged/young).
    ///
    /// # Safety
    /// `obj_addr` must be a valid live MMTk object reference address whose global side metadata
    /// is mapped (guaranteed whenever `needs_log_bit` is enabled by the active plan).
    #[inline(always)]
    unsafe fn side_log_bit_is_unlogged(obj_addr: usize) -> bool {
        let byte_addr =
            GLOBAL_LOG_BIT_BASE + (obj_addr >> (GLOBAL_LOG_BIT_LOG_BYTES_IN_REGION + 3));
        let bit_shift = (obj_addr >> GLOBAL_LOG_BIT_LOG_BYTES_IN_REGION) & 7;
        // SAFETY: Global side metadata is mapped for every allocated MMTk chunk when `needs_log_bit` is true.
        let byte = unsafe { *(byte_addr as *const u8) };
        ((byte >> bit_shift) & 1) != 0
    }

    /// Return the MMTk global side-table unlogged-bit layout for JIT inline write barriers.
    pub fn side_log_bit_layout() -> SideLogBitLayout {
        let enabled = MMTK_STATIC
            .get()
            .is_some_and(|m| m.get_plan().constraints().needs_log_bit);
        SideLogBitLayout {
            base_addr: GLOBAL_LOG_BIT_BASE,
            log_bytes_in_region: GLOBAL_LOG_BIT_LOG_BYTES_IN_REGION,
            unlogged_bit_value: 1,
            enabled,
        }
    }

    /// Returns `true` if the current stop-the-world GC is an exhaustive (full-heap) collection,
    /// or `false` during a generational nursery collection.
    #[inline]
    pub fn current_gc_is_exhaustive() -> bool {
        MMTK_STATIC.get().is_none_or(|m| {
            m.get_plan()
                .generational()
                .is_none_or(|gen_plan| !gen_plan.is_current_gc_nursery())
        })
    }

    fn flush_root_chunks<F: RootsWorkFactory<NessaSlot>>(
        factory: &mut F,
        slots: &mut Vec<NessaSlot>,
        pinned: &mut Vec<ObjectReference>,
        flush_all: bool,
    ) {
        if flush_all {
            if !pinned.is_empty() {
                factory.create_process_pinning_roots_work(std::mem::take(pinned));
            }
            if !slots.is_empty() {
                factory.create_process_roots_work(std::mem::take(slots));
            }
        } else {
            if slots.len() >= ROOT_PACKET_CAPACITY {
                let batch = std::mem::replace(slots, Vec::with_capacity(ROOT_PACKET_CAPACITY));
                factory.create_process_roots_work(batch);
            }
            if pinned.len() >= ROOT_PACKET_CAPACITY {
                let batch = std::mem::replace(pinned, Vec::with_capacity(ROOT_PACKET_CAPACITY));
                factory.create_process_pinning_roots_work(batch);
            }
        }
    }

    struct ScanOneRootSource<F: RootsWorkFactory<NessaSlot>> {
        context: usize,
        factory: F,
    }

    impl<F: RootsWorkFactory<NessaSlot>> GCWork<NessaVM> for ScanOneRootSource<F> {
        fn do_work(&mut self, _worker: &mut GCWorker<NessaVM>, _mmtk: &'static MMTK<NessaVM>) {
            let start = Instant::now();
            let mut slots = Vec::with_capacity(256);
            let mut pinned = Vec::new();
            // SAFETY: mutators are stopped for STW; `scan_root_source` holds the shared ROOTS read lock.
            unsafe {
                roots::scan_root_source(self.context, &mut |slot| {
                    if slot.is_pinning_root() {
                        if let Some(object) = slot.untagged().load() {
                            pinned.push(object);
                            flush_root_chunks(&mut self.factory, &mut slots, &mut pinned, false);
                        }
                    } else if slot.load().is_some() {
                        slots.push(slot);
                        flush_root_chunks(&mut self.factory, &mut slots, &mut pinned, false);
                    }
                });
            }
            flush_root_chunks(&mut self.factory, &mut slots, &mut pinned, true);
            stats::add_root_scan_ns(start.elapsed().as_nanos() as u64);
        }
    }

    pub struct NessaScanning;

    impl mmtk::vm::Scanning<NessaVM> for NessaScanning {
        fn scan_object<SV: SlotVisitor<NessaSlot>>(
            tls: VMWorkerThread,
            object: ObjectReference,
            slot_visitor: &mut SV,
        ) {
            let hdr_addr = NessaObjectModel::ref_to_header(object);
            // SAFETY: the collector supplies a live object with its initialized
            // aligned ObjectHeader immediately before the payload.
            let header: &ObjectHeader = unsafe { &*(hdr_addr.to_ptr::<ObjectHeader>()) };
            let payload_start = object.to_raw_address().as_usize();
            let shard_hint = tls.0.0.to_address().as_usize() >> 4;
            let leaf_skipped = visit_payload_reference_slots(payload_start, header, |slot_addr| {
                // Filter tagged immediates and null before enqueuing into MMTk's slot buffers.
                // SAFETY: `slot_addr` is an aligned 8-byte `TaggedValue` slot inside the live payload.
                let raw = unsafe { *(slot_addr as *const usize) };
                if (raw & 0b111) == 0 && raw != 0 {
                    // SAFETY: `slot_addr` lies within the live object payload and is 8-byte aligned.
                    slot_visitor.visit_slot(NessaSlot::from_address(unsafe {
                        Address::from_usize(slot_addr)
                    }));
                }
            });
            if leaf_skipped {
                stats::record_object_leaf_skipped(shard_hint);
            } else {
                stats::record_object_scanned(shard_hint);
            }
        }

        fn notify_initial_thread_scan_complete(_partial_scan: bool, _tls: VMWorkerThread) {}

        fn scan_roots_in_mutator_thread(
            _tls: VMWorkerThread,
            _mutator: &'static mut Mutator<NessaVM>,
            _factory: impl RootsWorkFactory<NessaSlot>,
        ) {
        }

        fn scan_vm_specific_roots(
            _tls: VMWorkerThread,
            mut factory: impl RootsWorkFactory<NessaSlot>,
        ) {
            let keys = roots::registered_root_keys();
            if keys.len() > 1 {
                let mmtk = mmtk_ref();
                for context in keys {
                    mmtk::memory_manager::add_work_packet(
                        mmtk,
                        WorkBucketStage::Prepare,
                        ScanOneRootSource {
                            context,
                            factory: factory.clone(),
                        },
                    );
                }
                return;
            }

            let start = Instant::now();
            let mut slots = Vec::with_capacity(256);
            let mut pinned = Vec::new();
            // SAFETY: root owners expose stable writable slots exclusively while
            // mutators are stopped. Native copied references alone require pinning.
            unsafe {
                roots::scan_roots(&mut |slot| {
                    if slot.is_pinning_root() {
                        if let Some(object) = slot.untagged().load() {
                            pinned.push(object);
                            flush_root_chunks(&mut factory, &mut slots, &mut pinned, false);
                        }
                    } else if slot.load().is_some() {
                        slots.push(slot);
                        flush_root_chunks(&mut factory, &mut slots, &mut pinned, false);
                    }
                });
            }
            flush_root_chunks(&mut factory, &mut slots, &mut pinned, true);
            stats::add_root_scan_ns(start.elapsed().as_nanos() as u64);
        }

        fn supports_return_barrier() -> bool {
            false
        }

        fn prepare_for_roots_re_scanning() {}

        fn process_weak_refs(
            worker: &mut mmtk::scheduler::GCWorker<NessaVM>,
            tracer_context: impl ObjectTracerContext<NessaVM>,
        ) -> bool {
            let start = Instant::now();
            // Run `external_rc::trace_stw` OUTSIDE `with_tracer` (it never calls `tracer.trace_object`).
            // SAFETY: weak processing follows the completed closure under STW.
            unsafe {
                external_rc::trace_stw();
            }

            let changed = if roots::has_conditional_roots() {
                tracer_context.with_tracer(worker, |tracer| {
                    // SAFETY: conditional roots run under STW with exclusive access.
                    unsafe {
                        roots::trace_conditional_roots(&mut |slot| {
                            let clean = slot.untagged();
                            if let Some(object) = clean.load() {
                                clean.store(tracer.trace_object(object));
                            }
                        })
                    }
                })
            } else {
                false
            };

            if !changed {
                let is_full_heap = current_gc_is_exhaustive();
                // SAFETY: fixed point reached under STW; unreachable owners cannot revive.
                unsafe {
                    roots::sweep_conditional_roots();
                    external_rc::sweep_stw(is_full_heap);
                };
            }
            stats::add_weak_sweep_ns(start.elapsed().as_nanos() as u64);
            changed
        }

        fn forward_weak_refs(
            worker: &mut mmtk::scheduler::GCWorker<NessaVM>,
            tracer_context: impl ObjectTracerContext<NessaVM>,
        ) {
            // SAFETY: two-phase collectors forward only retained roots under STW.
            unsafe {
                external_rc::forward_stw();
            }
            if roots::has_conditional_roots() {
                tracer_context.with_tracer(worker, |tracer| {
                    // SAFETY: conditional roots run under STW.
                    unsafe {
                        roots::forward_conditional_roots(&mut |slot| {
                            let clean = slot.untagged();
                            if let Some(object) = clean.load() {
                                clean.store(tracer.trace_object(object));
                            }
                        });
                    }
                });
            }
        }
    }

    static STW_START_TIME: Mutex<Option<Instant>> = Mutex::new(None);

    pub struct NessaCollection;

    impl mmtk::vm::Collection<NessaVM> for NessaCollection {
        fn stop_all_mutators<F>(_tls: VMWorkerThread, mut mutator_visitor: F)
        where
            F: FnMut(&'static mut Mutator<NessaVM>),
        {
            let stw_start = Instant::now();
            *STW_START_TIME.lock().unwrap() = Some(stw_start);
            let stopped = mutators::stop_all();
            // SAFETY: the barrier stopped operations before any root work starts.
            unsafe {
                roots::prepare_conditional_roots();
                external_rc::prepare_stw();
            };
            for pointer in stopped {
                // SAFETY: collection owns mutator access during the STW barrier.
                mutator_visitor(unsafe { &mut *pointer });
            }
        }

        fn resume_mutators(_tls: VMWorkerThread) {
            let pause_ns = STW_START_TIME
                .lock()
                .unwrap()
                .take()
                .map(|t| t.elapsed().as_nanos() as u64)
                .unwrap_or(0);
            let is_major = current_gc_is_exhaustive();
            let (used, total) = current_heap_bytes_snapshot();
            stats::record_gc_cycle(is_major, pause_ns, used, total);
            mutators::resume();
        }

        fn block_for_gc(tls: VMMutatorThread) {
            mutators::block(tls);
        }

        fn spawn_gc_thread(_tls: VMThread, ctx: GCThreadContext<NessaVM>) {
            match ctx {
                GCThreadContext::Worker(worker) => {
                    let mmtk = mmtk_ref();
                    std::thread::Builder::new()
                        .name("nessa-gc-worker".into())
                        .spawn(move || {
                            let identity = Box::new(0u8);
                            // SAFETY: token stays at stable address until worker.run returns.
                            let address =
                                unsafe { Address::from_usize((&*identity as *const u8) as usize) };
                            let tls =
                                VMWorkerThread(VMThread(OpaquePointer::from_address(address)));
                            worker.run(tls, mmtk);
                            drop(identity);
                        })
                        .expect("failed to spawn GC worker thread");
                }
            }
        }

        fn out_of_memory(_tls: VMThread, err_kind: AllocationError) {
            panic!("Nessa: out of memory ({err_kind:?})");
        }

        fn is_collection_enabled() -> bool {
            true
        }
    }

    pub struct NessaActivePlan;

    impl ActivePlan<NessaVM> for NessaActivePlan {
        fn is_mutator(tls: VMThread) -> bool {
            mutators::contains(tls)
        }

        fn mutator(tls: VMMutatorThread) -> &'static mut Mutator<NessaVM> {
            // SAFETY: MMTk calls this for a registered live mutator.
            unsafe { &mut *mutators::lookup(tls) }
        }

        fn mutators<'a>() -> Box<dyn Iterator<Item = &'a mut Mutator<NessaVM>> + 'a> {
            // SAFETY: MMTk enumerates mutators under the collection barrier.
            Box::new(
                mutators::pointers()
                    .into_iter()
                    .map(|ptr| unsafe { &mut *ptr }),
            )
        }

        fn number_of_mutators() -> usize {
            mutators::count()
        }
    }

    pub struct NessaReferenceGlue;

    impl ReferenceGlue<NessaVM> for NessaReferenceGlue {
        type FinalizableType = ObjectReference;
        fn clear_referent(_new_reference: ObjectReference) {}
        fn get_referent(_object: ObjectReference) -> Option<ObjectReference> {
            None
        }
        fn set_referent(_reff: ObjectReference, _referent: ObjectReference) {}
        fn enqueue_references(_references: &[ObjectReference], _tls: VMWorkerThread) {}
    }

    static MMTK_STATIC: OnceLock<&'static MMTK<NessaVM>> = OnceLock::new();
    static COLLECTION_INITIALIZED: std::sync::Once = std::sync::Once::new();

    fn mmtk_ref() -> &'static MMTK<NessaVM> {
        MMTK_STATIC.get().copied().expect("MMTk not initialized")
    }

    pub(crate) fn current_heap_bytes_snapshot() -> (usize, usize) {
        if let Some(m) = MMTK_STATIC.get().copied() {
            (
                mmtk::memory_manager::used_bytes(m),
                mmtk::memory_manager::total_bytes(m),
            )
        } else {
            (0, 0)
        }
    }

    const LARGE_OBJECT_THRESHOLD: usize = 8192;

    pub struct Heap {
        pub(crate) mutator: Box<Mutator<NessaVM>>,
        pub(crate) tls: VMMutatorThread,
        mutator_slot: Arc<mutators::MutatorSlot>,
        /// Direct pointer into `self.mutator`'s default `BumpPointer { cursor, limit }`.
        bump_pointer: *mut BumpPointer,
        /// Cached `plan.constraints().needs_log_bit` (true for `StickyImmix`, false for `Immix`).
        needs_write_barrier: bool,
        /// Per-heap lock-stripe cursor (`0..64`), avoiding per-allocation TLS access.
        stripe_cursor: u32,
        alloc_count: AtomicUsize,
        local_small_bytes: u64,
        _tls_identity: Box<u8>,
    }

    // SAFETY: moving Heap transfers exclusive ownership of its Box<Mutator> (stable address),
    // BumpPointer pointing inside that Box, and TLS allocation.
    unsafe impl Send for Heap {}

    impl Heap {
        pub fn completed_collections(&self) -> u64 {
            mutators::completed_collections()
        }

        /// Pointer to this heap's inline `[cursor, limit]` bump-pointer pair for JIT fast-path allocation.
        #[inline(always)]
        pub fn bump_pointer_ptr(&self) -> *mut usize {
            self.bump_pointer.cast::<usize>()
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
            mmtk_ref().handle_user_collection_request(self.tls, true, true)
        }

        /// # Safety
        /// Heap must outlive the returned guard; exclusive per thread.
        #[inline]
        pub unsafe fn begin_operation(&self) -> MutatorSession<'static> {
            mutators::begin_slot(&self.mutator_slot)
        }

        /// # Safety
        /// Same requirements as `begin_operation`.
        #[inline]
        pub unsafe fn begin_execution(
            &self,
        ) -> Result<MutatorSession<'static>, MutatorAccessError> {
            mutators::begin_execution_slot(&self.mutator_slot)
        }

        /// Inline bump-pointer allocation for `total_size <= LARGE_OBJECT_THRESHOLD`.
        ///
        /// Memory returned by `ImmixSpace` / `ImmixAllocator` / `CopySpace` is already zeroed by MMTk,
        /// and `initialize_object_metadata` is a no-op without `vo_bit`.
        #[inline(always)]
        fn alloc_small_raw(&mut self, total_size: usize) -> Address {
            debug_assert!(total_size >= ObjectHeader::SIZE);
            debug_assert!(total_size <= LARGE_OBJECT_THRESHOLD);
            debug_assert_eq!(total_size & 7, 0);

            if !self.bump_pointer.is_null() {
                // SAFETY: `bump_pointer` points into `self.mutator` which we exclusively own via `&mut self`.
                let bp = unsafe { &mut *self.bump_pointer };
                let cursor = bp.cursor;
                let new_cursor_raw = cursor.as_usize().wrapping_add(total_size);
                if new_cursor_raw <= bp.limit.as_usize() && new_cursor_raw > cursor.as_usize() {
                    // SAFETY: `new_cursor_raw` lies within `(cursor, bp.limit]` in the active bump block.
                    bp.cursor = unsafe { Address::from_usize(new_cursor_raw) };
                    return cursor;
                }
            }
            self.alloc_small_slow(total_size)
        }

        #[cold]
        #[inline(never)]
        fn alloc_small_slow(&mut self, total_size: usize) -> Address {
            self.flush_local_bytes();
            // Delegate to `mmtk::memory_manager::alloc` (NOT `alloc_slow`) so `ImmixAllocator::alloc`
            // preserves line hole recycling (`alloc_slow_hot`) and overflow blocks (`overflow_alloc`).
            mmtk::memory_manager::alloc(
                &mut *self.mutator,
                total_size,
                8,
                0,
                AllocationSemantics::Default,
            )
        }

        /// Allocate a zero-initialized `Ordinary` object with `ScanKind::AllTagged`.
        ///
        /// # Safety
        /// Hold a mutator operation and root/publish returned pointer before safepoint.
        #[inline]
        pub unsafe fn alloc_object(
            &mut self,
            type_index: TypeIndex,
            payload_words: u16,
        ) -> Option<NonNull<u8>> {
            // SAFETY: caller upholds mutator/root invariants.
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

        /// Allocate an `Ordinary` object whose payload will be immediately overwritten by the caller.
        ///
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

        /// Allocate a zero-initialized `Ordinary` object tagged with a specific [`ScanKind`].
        ///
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

        /// Allocate an `Ordinary` object tagged with [`ScanKind`] for immediate caller initialization.
        ///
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

        /// Allocate an object with an explicit [`PayloadRole`] for immediate caller initialization.
        ///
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

        #[inline]
        unsafe fn alloc_with_role_and_scan(
            &mut self,
            type_index: TypeIndex,
            payload_words: u16,
            role: PayloadRole,
            scan_kind: ScanKind,
            uninit: bool,
        ) -> Option<NonNull<u8>> {
            let payload_bytes = payload_words as usize * 8;
            let total_size = ObjectHeader::SIZE + payload_bytes;

            if total_size <= LARGE_OBJECT_THRESHOLD {
                let addr = self.alloc_small_raw(total_size);
                if addr.is_zero() {
                    return None;
                }
                let stripe = self.next_stripe();
                let mut header = ObjectHeader::new_with_stripe_and_scan(
                    type_index,
                    payload_words,
                    stripe,
                    scan_kind,
                );
                header.gc_meta |= (role as u32) << 19;
                // SAFETY: `addr` owns `total_size` pre-zeroed 8-byte aligned bytes.
                unsafe { std::ptr::write(addr.to_mut_ptr::<ObjectHeader>(), header) };
                let payload_addr = addr + ObjectHeader::SIZE;
                self.record_small_alloc_bytes(total_size);
                let prev = *self.alloc_count.get_mut();
                *self.alloc_count.get_mut() = prev.wrapping_add(1);
                return NonNull::new(payload_addr.to_mut_ptr::<u8>());
            }

            // Large Object Space (`> 8 KiB`): `LargeObjectSpace` has `zeroed = false` and requires `post_alloc`.
            self.alloc_los_with_role_and_scan(
                type_index,
                payload_words,
                role,
                scan_kind,
                payload_bytes,
                total_size,
                uninit,
            )
        }

        #[cold]
        #[allow(clippy::too_many_arguments)]
        fn alloc_los_with_role_and_scan(
            &mut self,
            type_index: TypeIndex,
            payload_words: u16,
            role: PayloadRole,
            scan_kind: ScanKind,
            payload_bytes: usize,
            total_size: usize,
            uninit: bool,
        ) -> Option<NonNull<u8>> {
            let mutator = &mut *self.mutator;
            let addr =
                mmtk::memory_manager::alloc(mutator, total_size, 8, 0, AllocationSemantics::Los);
            if addr.is_zero() {
                return None;
            }
            let stripe = self.next_stripe();
            let mut header = ObjectHeader::new_with_stripe_and_scan(
                type_index,
                payload_words,
                stripe,
                scan_kind,
            );
            header.gc_meta |= (role as u32) << 19;
            // SAFETY: `addr` owns `total_size` 8-byte aligned writable bytes in LOS.
            unsafe { std::ptr::write(addr.to_mut_ptr::<ObjectHeader>(), header) };
            let payload_addr = addr + ObjectHeader::SIZE;
            if !uninit && payload_bytes > 0 {
                // SAFETY: `payload_addr` points to `payload_bytes` freshly allocated writable bytes.
                unsafe {
                    std::ptr::write_bytes(payload_addr.to_mut_ptr::<u8>(), 0, payload_bytes);
                }
            }
            // SAFETY: `payload_addr` is non-zero and 8-byte aligned (header is 16 bytes).
            let objref = unsafe { ObjectReference::from_raw_address_unchecked(payload_addr) };
            mmtk::memory_manager::post_alloc(
                &mut *self.mutator,
                objref,
                total_size,
                AllocationSemantics::Los,
            );
            stats::add_bytes_allocated_los(total_size as u64);
            let prev = *self.alloc_count.get_mut();
            *self.alloc_count.get_mut() = prev.wrapping_add(1);
            NonNull::new(payload_addr.to_mut_ptr::<u8>())
        }

        /// # Safety
        /// Caller holds mutator operation and initializes 3-word Error envelope before safepoint.
        #[inline]
        pub unsafe fn alloc_error_envelope(
            &mut self,
            type_index: TypeIndex,
        ) -> Option<NonNull<u8>> {
            // SAFETY: caller upholds mutator/root invariants; role is stamped prior to publication.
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
        /// Caller holds mutator operation and publishes returned byte buffer before safepoint.
        pub unsafe fn alloc_byte_buffer(
            &mut self,
            type_index: TypeIndex,
            byte_len: usize,
        ) -> Option<NonNull<u8>> {
            // SAFETY: caller upholds mutator/root invariants.
            unsafe { self.alloc_byte_buffer_inner(type_index, byte_len, false) }
        }

        /// Allocate a `ByteBuffer` without zeroing LOS memory when the caller immediately fills it.
        ///
        /// # Safety
        /// Caller holds mutator operation and initializes all bytes read before publication.
        pub unsafe fn alloc_byte_buffer_uninit(
            &mut self,
            type_index: TypeIndex,
            byte_len: usize,
        ) -> Option<NonNull<u8>> {
            // SAFETY: caller upholds mutator/root and initialization invariants.
            unsafe { self.alloc_byte_buffer_inner(type_index, byte_len, true) }
        }

        unsafe fn alloc_byte_buffer_inner(
            &mut self,
            type_index: TypeIndex,
            byte_len: usize,
            uninit: bool,
        ) -> Option<NonNull<u8>> {
            let payload_words = byte_len.checked_add(7)? / 8;
            let header = ObjectHeader::new_byte_buffer(type_index, payload_words)?;
            let payload_bytes = payload_words.checked_mul(8)?;
            let total_size = ObjectHeader::SIZE.checked_add(payload_bytes)?;

            if total_size <= LARGE_OBJECT_THRESHOLD {
                let addr = self.alloc_small_raw(total_size);
                if addr.is_zero() {
                    return None;
                }
                // SAFETY: `addr` owns `total_size` pre-zeroed 8-byte aligned bytes.
                unsafe { std::ptr::write(addr.to_mut_ptr::<ObjectHeader>(), header) };
                let payload_addr = addr + ObjectHeader::SIZE;
                self.record_small_alloc_bytes(total_size);
                let prev = *self.alloc_count.get_mut();
                *self.alloc_count.get_mut() = prev.wrapping_add(1);
                return NonNull::new(payload_addr.to_mut_ptr::<u8>());
            }

            let mutator = &mut *self.mutator;
            let addr =
                mmtk::memory_manager::alloc(mutator, total_size, 8, 0, AllocationSemantics::Los);
            if addr.is_zero() {
                return None;
            }
            // SAFETY: `addr` owns `total_size` 8-byte aligned writable bytes in LOS.
            unsafe { std::ptr::write(addr.to_mut_ptr::<ObjectHeader>(), header) };
            let payload_addr = addr + ObjectHeader::SIZE;
            if !uninit && payload_bytes > 0 {
                // SAFETY: `payload_addr` points to `payload_bytes` freshly allocated writable bytes.
                unsafe {
                    std::ptr::write_bytes(payload_addr.to_mut_ptr::<u8>(), 0, payload_bytes);
                }
            }
            // SAFETY: `payload_addr` is non-zero and 8-byte aligned.
            let objref = unsafe { ObjectReference::from_raw_address_unchecked(payload_addr) };
            mmtk::memory_manager::post_alloc(
                &mut *self.mutator,
                objref,
                total_size,
                AllocationSemantics::Los,
            );
            stats::add_bytes_allocated_los(total_size as u64);
            let prev = *self.alloc_count.get_mut();
            *self.alloc_count.get_mut() = prev.wrapping_add(1);
            NonNull::new(payload_addr.to_mut_ptr::<u8>())
        }

        /// Allocate a scanned `TaggedValue`-slot object of `payload_words` words,
        /// using [`PayloadRole::Ordinary`] up to `u16::MAX` words and switching
        /// transparently to [`PayloadRole::LargeTagged`] up to [`MAX_LARGE_TAGGED_WORDS`].
        ///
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
                self.alloc_tagged_words_inner(type_index, payload_words, ScanKind::AllTagged, false)
            }
        }

        /// Allocate a scanned `TaggedValue`-slot object of `payload_words` words without zeroing LOS memory.
        ///
        /// # Safety
        /// Caller must initialize all payload slots before the next allocation or safepoint.
        pub unsafe fn alloc_tagged_words_uninit(
            &mut self,
            type_index: TypeIndex,
            payload_words: usize,
        ) -> Option<NonNull<u8>> {
            // SAFETY: caller upholds mutator/root and initialization invariants.
            unsafe {
                self.alloc_tagged_words_inner(type_index, payload_words, ScanKind::AllTagged, true)
            }
        }

        /// Allocate a `TaggedValue`-slot object of `payload_words` words with an explicit [`ScanKind`].
        ///
        /// # Safety
        /// Caller guarantees `scan_kind` accurately describes pointer slots in payload.
        pub unsafe fn alloc_tagged_words_with_scan(
            &mut self,
            type_index: TypeIndex,
            payload_words: usize,
            scan_kind: ScanKind,
            uninit: bool,
        ) -> Option<NonNull<u8>> {
            // SAFETY: caller upholds mutator/root, `scan_kind`, and initialization invariants.
            unsafe { self.alloc_tagged_words_inner(type_index, payload_words, scan_kind, uninit) }
        }

        unsafe fn alloc_tagged_words_inner(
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
            let semantics = AllocationSemantics::Los;

            let mutator = &mut *self.mutator;
            let addr = mmtk::memory_manager::alloc(mutator, total_size, 8, 0, semantics);
            if addr.is_zero() {
                return None;
            }

            let stripe = self.next_stripe();
            let header =
                ObjectHeader::new_large_tagged_with_stripe_and_scan(type_index, stripe, scan_kind);
            let hdr_addr = addr + LARGE_TAGGED_PREFIX_BYTES;
            let payload_addr = addr + header_offset;
            // SAFETY: `addr` owns `total_size` 8-byte-aligned writable bytes:
            // `[0..8]` = `u64` word count, `[8..24]` = `ObjectHeader`, `[24..]` = payload slots.
            unsafe {
                std::ptr::write(addr.to_mut_ptr::<u64>(), payload_words as u64);
                std::ptr::write(hdr_addr.to_mut_ptr::<ObjectHeader>(), header);
                if !uninit && payload_bytes > 0 {
                    std::ptr::write_bytes(payload_addr.to_mut_ptr::<u8>(), 0, payload_bytes);
                }
            }
            // SAFETY: `payload_addr` is non-zero and 8-byte aligned.
            let objref = unsafe { ObjectReference::from_raw_address_unchecked(payload_addr) };
            mmtk::memory_manager::post_alloc(&mut *self.mutator, objref, total_size, semantics);
            stats::add_bytes_allocated_los(total_size as u64);
            let prev = *self.alloc_count.get_mut();
            *self.alloc_count.get_mut() = prev.wrapping_add(1);

            NonNull::new(payload_addr.to_mut_ptr::<u8>())
        }

        /// Allocate a 3-word [`PayloadRole::ExternalRc`] thin shell in Immix bound to
        /// `handle` over `offset..(offset + len)`.
        ///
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
            // SAFETY: Caller holds an active mutator operation; `handle` is not yet in
            // `EXTERNAL_RC_REGISTRY`, so any GC inside allocation cannot sweep it.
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
            // SAFETY: `ptr` owns 3 aligned `u64` words under exclusive mutator ownership;
            // `register_shell` writes word 0 (`raw_handle`) and registers the `WeakObject`.
            unsafe {
                words.add(1).write(offset as u64);
                words.add(2).write(len as u64);
                external_rc::register_shell(ptr.as_ptr(), handle);
            }
            Some(ptr)
        }

        // -------------------------------------------------------------------
        // Generational Write Barriers (`StickyImmix`)
        // -------------------------------------------------------------------

        /// Post-write barrier after writing `target_raw` into `slot` of managed object `src_payload`.
        ///
        /// Fast-path skips immediately when barriers are disabled (`Immix`), when `target_raw` is a
        /// tagged immediate/null, or when `src_payload` is already logged / in the nursery.
        ///
        /// # Safety
        /// `src_payload` must be a live managed object payload and `slot` an aligned 8-byte slot
        /// inside it, within an active mutator session.
        #[inline(always)]
        pub unsafe fn write_barrier_post(
            &mut self,
            src_payload: *mut u8,
            slot: *mut u64,
            target_raw: u64,
        ) {
            if !self.needs_write_barrier {
                return;
            }
            if (target_raw & 0b111) != 0 || target_raw == 0 {
                return;
            }
            let src_addr = src_payload as usize;
            // SAFETY: `src_payload` is a live MMTk object and `needs_write_barrier` implies global log bit is mapped.
            if unsafe { !side_log_bit_is_unlogged(src_addr) } {
                return;
            }
            // SAFETY: caller upholds live object, slot, and active mutator invariants.
            unsafe { self.write_barrier_post_slow(src_payload, slot, target_raw) };
        }

        #[cold]
        #[inline(never)]
        unsafe fn write_barrier_post_slow(
            &mut self,
            src_payload: *mut u8,
            slot: *mut u64,
            target_raw: u64,
        ) {
            // SAFETY: `src_payload` is a non-null 8-byte aligned managed object payload.
            let src = unsafe {
                ObjectReference::from_raw_address_unchecked(Address::from_usize(
                    src_payload as usize,
                ))
            };
            // SAFETY: `target_raw` is a heap-tagged address checked by `write_barrier_post`.
            let target = ObjectReference::from_raw_address(unsafe {
                Address::from_usize(target_raw as usize)
            });
            // SAFETY: `slot` is an aligned 8-byte slot inside `src_payload`.
            let nessa_slot = unsafe { NessaSlot::from_raw_ptr(slot.cast_const()) };
            self.mutator
                .barrier()
                .object_reference_write_slow(src, nessa_slot, target);
        }

        /// Post-write object barrier for bulk/container mutations or LOS writes on `src_payload`.
        ///
        /// # Safety
        /// `src_payload` must be a live managed object payload within an active mutator session.
        #[inline(always)]
        pub unsafe fn write_barrier_object(&mut self, src_payload: *mut u8) {
            if !self.needs_write_barrier {
                return;
            }
            let src_addr = src_payload as usize;
            // SAFETY: `src_payload` is a live MMTk object and global log bit is mapped.
            if unsafe { !side_log_bit_is_unlogged(src_addr) } {
                return;
            }
            // SAFETY: caller guarantees `src_payload` is a live managed object payload.
            unsafe { self.write_barrier_slow(src_payload) };
        }

        /// Cold write-barrier slow path for JIT code after an inline unlogged-bit check succeeds.
        ///
        /// # Safety
        /// `src_payload` must be a live managed object payload within an active mutator session.
        #[cold]
        #[inline(never)]
        pub unsafe fn write_barrier_slow(&mut self, src_payload: *mut u8) {
            if !self.needs_write_barrier {
                return;
            }
            // SAFETY: `src_payload` is a non-null 8-byte aligned managed object payload.
            let src = unsafe {
                ObjectReference::from_raw_address_unchecked(Address::from_usize(
                    src_payload as usize,
                ))
            };
            let slot = NessaSlot::from_address(src.to_raw_address());
            self.mutator
                .barrier()
                .object_reference_write_slow(src, slot, None);
        }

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
                && !mmtk_ref().handle_user_collection_request(self.tls, true, true)
            {
                GC_FLAGS.gc_requested.store(false, Ordering::Release);
            }
        }

        pub fn alloc_count(&self) -> usize {
            self.alloc_count.load(Ordering::Relaxed)
        }

        /// # Safety
        /// The pointer must originate from `alloc_object`.
        #[inline]
        pub unsafe fn header_of(payload_ptr: NonNull<u8>) -> &'static mut ObjectHeader {
            unsafe { ObjectHeader::from_payload_ptr_mut(payload_ptr.as_ptr()) }
        }
    }

    impl Drop for Heap {
        fn drop(&mut self) {
            self.flush_local_bytes();
            let lifecycle = mutators::lifecycle();
            lifecycle.unregister(self.tls);
            mmtk::memory_manager::destroy_mutator(&mut self.mutator);
        }
    }

    fn parse_env_mb(var: &str) -> Option<usize> {
        let raw = std::env::var(var).ok()?;
        let mb = raw.trim().parse::<usize>().ok()?;
        if mb == 0 {
            return None;
        }
        mb.checked_mul(1024 * 1024)
    }

    fn resolve_plan(config: &GcConfig) -> GcPlan {
        if let Ok(env_plan) = std::env::var("NESSA_GC_PLAN")
            && let Some(parsed) = GcPlan::from_str_loose(&env_plan)
        {
            return parsed;
        }
        config.plan
    }

    fn resolve_gc_threads(config: &GcConfig) -> usize {
        for var in ["NESSA_GC_THREADS", "MMTK_THREADS"] {
            if let Ok(raw) = std::env::var(var)
                && let Ok(n) = raw.trim().parse::<usize>()
                && n > 0
            {
                return n;
            }
        }
        if config.gc_threads > 0 {
            config.gc_threads
        } else {
            std::thread::available_parallelism()
                .map(|n| n.get().clamp(1, DEFAULT_MAX_GC_THREADS))
                .unwrap_or(1)
        }
    }

    fn resolve_heap_trigger(
        config: &GcConfig,
        min_heap_size: usize,
        max_heap_size: usize,
    ) -> (GCTriggerSelector, usize) {
        if let Some(fixed_bytes) = parse_env_mb("NESSA_HEAP_SIZE_MB") {
            return (GCTriggerSelector::FixedHeapSize(fixed_bytes), fixed_bytes);
        }
        let env_min = parse_env_mb("NESSA_HEAP_MIN_MB");
        let env_max = parse_env_mb("NESSA_HEAP_MAX_MB");
        if env_min.is_some() || env_max.is_some() {
            let min = env_min.unwrap_or(min_heap_size);
            let max = env_max.unwrap_or(max_heap_size).max(min);
            return (
                GCTriggerSelector::DynamicHeapSize(min, max),
                min.clamp(32 * 1024 * 1024, 64 * 1024 * 1024),
            );
        }
        if config.heap_size > 0 {
            (
                GCTriggerSelector::FixedHeapSize(config.heap_size),
                config.heap_size,
            )
        } else {
            let min = min_heap_size.max(4 * 1024 * 1024);
            let max = max_heap_size.max(min);
            (
                GCTriggerSelector::DynamicHeapSize(min, max),
                min.clamp(32 * 1024 * 1024, 64 * 1024 * 1024),
            )
        }
    }

    /// Initialize a mutator [`Heap`] using explicit dynamic heap bounds when `config.heap_size == 0`.
    pub fn gc_init_with_dynamic_bounds(
        config: &GcConfig,
        min_heap_size: usize,
        max_heap_size: usize,
    ) -> Heap {
        let mmtk_static = *MMTK_STATIC.get_or_init(|| {
            let mut builder = MMTKBuilder::new();
            let plan = resolve_plan(config);
            let plan_selector = match plan {
                GcPlan::Immix => PlanSelector::Immix,
                GcPlan::StickyImmix => PlanSelector::StickyImmix,
            };
            builder.options.plan.set(plan_selector);
            stats::set_active_plan_name(plan.as_mmtk_name());

            let gc_threads = resolve_gc_threads(config);
            builder.options.threads.set(gc_threads);

            let (trigger, external_pressure_basis) =
                resolve_heap_trigger(config, min_heap_size, max_heap_size);
            builder.options.gc_trigger.set(trigger);
            builder.options.no_reference_types.set(true);
            builder.options.no_finalizer.set(true);

            external_rc::init_pressure_threshold(external_pressure_basis);

            let mmtk_box = mmtk::memory_manager::mmtk_init::<NessaVM>(&builder);
            Box::leak(mmtk_box)
        });

        COLLECTION_INITIALIZED.call_once(|| {
            mmtk::memory_manager::initialize_collection(
                mmtk_static,
                VMThread(OpaquePointer::UNINITIALIZED),
            );
        });

        let tls_identity = Box::new(0u8);
        let address = unsafe { Address::from_usize((&*tls_identity as *const u8) as usize) };
        let tls = VMMutatorThread(VMThread(OpaquePointer::from_address(address)));
        let lifecycle = mutators::lifecycle();
        let mut mutator = mmtk::memory_manager::bind_mutator(mmtk_static, tls);
        let default_selector =
            mmtk::memory_manager::get_allocator_mapping(mmtk_static, AllocationSemantics::Default);
        let bump_pointer = match AllocatorInfo::new::<NessaVM>(default_selector) {
            AllocatorInfo::BumpPointer {
                bump_pointer_offset,
            } => {
                // SAFETY: `bump_pointer_offset` is the verified `#[repr(C)]` offset of
                // `BumpPointer` inside `Mutator<NessaVM>` at its stable heap address.
                unsafe {
                    (&mut *mutator as *mut Mutator<NessaVM>)
                        .cast::<u8>()
                        .add(bump_pointer_offset)
                        .cast::<BumpPointer>()
                }
            }
            _ => std::ptr::null_mut(),
        };
        let needs_write_barrier = mmtk_static.get_plan().constraints().needs_log_bit;
        let mutator_slot = lifecycle.register(tls, &mut *mutator);

        Heap {
            mutator,
            tls,
            mutator_slot,
            bump_pointer,
            needs_write_barrier,
            stripe_cursor: (address.as_usize() >> 4) as u32 & 0x3F,
            alloc_count: AtomicUsize::new(0),
            local_small_bytes: 0,
            _tls_identity: tls_identity,
        }
    }

    pub fn gc_init(config: &GcConfig) -> Heap {
        gc_init_with_dynamic_bounds(config, DEFAULT_MIN_HEAP_SIZE, DEFAULT_MAX_HEAP_SIZE)
    }
}

#[cfg(unix)]
pub(crate) fn current_heap_bytes_snapshot() -> (usize, usize) {
    unix_mmtk::current_heap_bytes_snapshot()
}

#[cfg(windows)]
pub(crate) fn current_heap_bytes_snapshot() -> (usize, usize) {
    win_gc::current_heap_bytes_snapshot()
}

#[cfg(unix)]
pub use unix_mmtk::{
    Heap, NessaActivePlan, NessaCollection, NessaMemorySlice, NessaObjectModel, NessaReferenceGlue,
    NessaScanning, NessaSlotIterator, current_gc_is_exhaustive, gc_init,
    gc_init_with_dynamic_bounds, side_log_bit_layout,
};

// ---------------------------------------------------------------------------
// GcPlan, GcConfig & GcFlags
// ---------------------------------------------------------------------------

/// Supported MMTk garbage collector plans.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum GcPlan {
    #[default]
    StickyImmix,
    Immix,
}

impl GcPlan {
    /// Canonical MMTk plan name.
    pub const fn as_mmtk_name(self) -> &'static str {
        match self {
            Self::StickyImmix => "StickyImmix",
            Self::Immix => "Immix",
        }
    }

    /// Case-insensitive parser accepting `"sticky_immix"`, `"StickyImmix"`, `"immix"`, `"Immix"`.
    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sticky_immix" | "stickyimmix" | "sticky-immix" => Some(Self::StickyImmix),
            "immix" => Some(Self::Immix),
            _ => None,
        }
    }
}

impl fmt::Display for GcPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_mmtk_name())
    }
}

impl FromStr for GcPlan {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_str_loose(s).ok_or_else(|| format!("unknown GC plan: {s}"))
    }
}

impl From<&str> for GcPlan {
    fn from(s: &str) -> Self {
        Self::from_str_loose(s).unwrap_or_default()
    }
}

impl From<String> for GcPlan {
    fn from(s: String) -> Self {
        Self::from_str_loose(&s).unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcConfig {
    /// Fixed heap size in bytes when `> 0`.
    /// When `0` (the default), uses dynamic `MemBalancer` sizing (`64 MiB ..= 1024 MiB`),
    /// overridable via `NESSA_HEAP_SIZE_MB` or `NESSA_HEAP_MIN_MB` / `NESSA_HEAP_MAX_MB`.
    pub heap_size: usize,
    pub plan: GcPlan,
    /// Number of GC worker threads (`0` = auto, capped at [`DEFAULT_MAX_GC_THREADS`]).
    pub gc_threads: usize,
}

impl Default for GcConfig {
    fn default() -> Self {
        Self {
            heap_size: 0,
            plan: GcPlan::StickyImmix,
            gc_threads: 0,
        }
    }
}

#[derive(Default)]
pub struct GcFlags {
    pub gc_requested: AtomicBool,
    pub preempt_requested: AtomicBool,
}

impl GcFlags {
    pub const fn new() -> Self {
        Self {
            gc_requested: AtomicBool::new(false),
            preempt_requested: AtomicBool::new(false),
        }
    }

    #[inline(always)]
    pub fn should_yield(&self) -> bool {
        self.gc_requested.load(Ordering::Relaxed) || self.preempt_requested.load(Ordering::Relaxed)
    }
}

pub static GC_FLAGS: GcFlags = GcFlags::new();

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_heaps_have_distinct_mutators_and_drop_independently() {
        let first = gc_init(&GcConfig::default());
        let mut second = gc_init(&GcConfig::default());
        let first_tls = first.tls;
        let second_tls = second.tls;
        assert_ne!(first_tls, second_tls);
        assert!(NessaActivePlan::is_mutator(first_tls.0));
        assert!(NessaActivePlan::is_mutator(second_tls.0));
        let first_pointer = &*first.mutator as *const mutators::RawMutator;
        let second_pointer = &*second.mutator as *const mutators::RawMutator;
        assert_eq!(mutators::lookup(first_tls).cast_const(), first_pointer);
        assert_eq!(mutators::lookup(second_tls).cast_const(), second_pointer);
        let pointers = mutators::pointers();
        assert!(pointers.contains(&(first_pointer as *mut _)));
        assert!(pointers.contains(&(second_pointer as *mut _)));

        drop(first);
        assert!(!NessaActivePlan::is_mutator(first_tls.0));
        assert!(NessaActivePlan::is_mutator(second_tls.0));
        assert_eq!(mutators::lookup(second_tls).cast_const(), second_pointer);
        // SAFETY: second remains alive and is exclusively used on this thread.
        let operation = unsafe { second.begin_operation() };
        // SAFETY: this operation reads then discards the object without any
        // subsequent allocation or publication of its unrooted pointer.
        let payload = unsafe { second.alloc_object(Intrinsic::Str.type_index(), 2) }.unwrap();
        // SAFETY: allocation is live and no collection is requested in this test.
        let header = unsafe { Heap::header_of(payload) };
        assert_eq!(header.type_index, Intrinsic::Str.type_index());
        assert_eq!(header.payload_words(), 2);
        drop(operation);

        // A collection snapshot must retain its mutators even if a moved Heap
        // is concurrently destroyed. This tests lifetime freezing, not STW.
        struct FrozenRegistry;
        impl Drop for FrozenRegistry {
            fn drop(&mut self) {
                mutators::resume();
            }
        }
        let _snapshot = mutators::stop_all();
        let frozen = FrozenRegistry;
        let (started_sender, started) = std::sync::mpsc::channel();
        let (finished_sender, finished) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            started_sender.send(()).unwrap();
            drop(second);
            finished_sender.send(()).unwrap();
        });
        started.recv().unwrap();
        assert!(NessaActivePlan::is_mutator(second_tls.0));
        assert!(finished.try_recv().is_err());
        drop(frozen);
        finished
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        thread.join().unwrap();
        assert!(!NessaActivePlan::is_mutator(second_tls.0));
    }

    #[test]
    fn object_header_layout_and_compact_slot() {
        assert_eq!(ObjectHeader::SIZE, 16);
        assert_eq!(std::mem::size_of::<NessaSlot>(), 8);
        let hdr = ObjectHeader::new(TypeIndex::from_raw(42), 3);
        assert_eq!(hdr.payload_words(), 3);
        assert_eq!(hdr.object_size(), 16 + 24);
        assert_eq!(hdr.scan_kind(), ScanKind::AllTagged);
        assert_eq!(hdr.hash_or_fwd, 0);
    }

    #[test]
    fn payload_size_survives_gc_metadata_changes_at_large_object_boundaries() {
        for words in [8191, 8192, u16::MAX] {
            let mut header = ObjectHeader::new(Intrinsic::Str.type_index(), words);
            header.gc_meta |= (1 << 31) | 0b111; // upper bit + reserved collector bits
            assert_eq!(header.payload_words(), words as usize);
            assert_eq!(
                header.object_size(),
                ObjectHeader::SIZE + words as usize * 8
            );
            header.gc_meta &= !(1 << 31);
            assert_eq!(header.payload_words(), words as usize);
        }
    }

    #[test]
    fn gc_flags_default_and_plan_parsing() {
        let flags = GcFlags::new();
        assert!(!flags.should_yield());
        assert_eq!(GcPlan::default(), GcPlan::StickyImmix);
        assert_eq!(GcPlan::from("Immix"), GcPlan::Immix);
        assert_eq!(GcPlan::from("immix"), GcPlan::Immix);
        assert_eq!(GcPlan::from("sticky_immix"), GcPlan::StickyImmix);
        assert_eq!(GcPlan::from("StickyImmix".to_string()), GcPlan::StickyImmix);
        assert_eq!(GcConfig::default().plan, GcPlan::StickyImmix);
        assert_eq!(GcConfig::default().heap_size, 0);
    }

    #[test]
    fn scanning_skips_scalar_layout_words_and_visits_closure_captures() {
        #[repr(C)]
        struct Fixture {
            header: ObjectHeader,
            payload: [u64; 4],
        }

        for (kind, expected_words) in [
            (Intrinsic::Str.type_index(), Vec::new()),
            (Intrinsic::Continuation.type_index(), Vec::new()),
            (Intrinsic::I64.type_index(), Vec::new()),
            (Intrinsic::U128.type_index(), Vec::new()),
            (Intrinsic::I128.type_index(), Vec::new()),
            (Intrinsic::F64.type_index(), Vec::new()),
            (Intrinsic::Closure.type_index(), vec![2usize, 3]),
            (TypeIndex::from_raw(1000), vec![0usize, 1, 2, 3]),
        ] {
            let fixture = Fixture {
                header: ObjectHeader::new(kind, 4),
                payload: [8, 2, 16, 24],
            };
            let payload_addr = fixture.payload.as_ptr() as usize;
            let mut visited = Vec::new();
            visit_payload_reference_slots(payload_addr, &fixture.header, |addr| visited.push(addr));
            let expected: Vec<_> = expected_words
                .into_iter()
                .map(|index| payload_addr + index * 8)
                .collect();
            assert_eq!(visited, expected);
        }
    }

    #[test]
    fn scan_kind_variants_visit_exact_expected_slots() {
        #[repr(C)]
        struct Fixture {
            header: ObjectHeader,
            payload: [u64; 8],
        }

        for (scan_kind, expected_words, expected_leaf) in [
            (ScanKind::Leaf, vec![], true),
            (ScanKind::SkipFirstWord, vec![1, 2, 3, 4, 5, 6, 7], false),
            (ScanKind::MapBuffer, vec![2, 3, 6, 7], false),
            (ScanKind::Slot2Only, vec![2], false),
            (ScanKind::Slot3Only, vec![3], false),
            (ScanKind::AllTagged, vec![0, 1, 2, 3, 4, 5, 6, 7], false),
        ] {
            let header =
                ObjectHeader::new_with_stripe_and_scan(TypeIndex::from_raw(999), 8, 17, scan_kind);
            assert_eq!(header.scan_kind(), scan_kind);
            assert_eq!(header.stripe_index(), 17);
            // Verify JIT's `GC_META_ROLE_AND_WORDS_MASK` (`0x003F_FFF8`) is unaffected by ScanKind!
            assert_eq!(header.gc_meta & 0x003F_FFF8, 8 << 3);

            let mut fixture = Fixture {
                header,
                payload: [0; 8],
            };
            let payload_addr = fixture.payload.as_ptr() as usize;
            let mut visited = Vec::new();
            let leaf = visit_payload_reference_slots(payload_addr, &fixture.header, |addr| {
                visited.push(addr);
            });
            assert_eq!(leaf, expected_leaf);
            let expected: Vec<_> = expected_words
                .into_iter()
                .map(|i| payload_addr + i * 8)
                .collect();
            assert_eq!(visited, expected);

            // Mutating ScanKind preserves stripe & word count.
            fixture.header.set_scan_kind(ScanKind::Leaf);
            assert_eq!(fixture.header.scan_kind(), ScanKind::Leaf);
            assert_eq!(fixture.header.stripe_index(), 17);
            assert_eq!(fixture.header.payload_words(), 8);
        }
    }

    #[test]
    fn error_role_scans_only_payload_and_survives_metadata_bits() {
        #[repr(C)]
        struct Fixture {
            header: ObjectHeader,
            payload: [u64; 3],
        }
        let mut header = ObjectHeader::new(TypeIndex::from_raw(1000), 3);
        header.gc_meta |= (PayloadRole::ErrorEnvelope as u32) << 19;
        header.gc_meta |= 7;
        assert_eq!(header.payload_role(), Some(PayloadRole::ErrorEnvelope));
        assert_eq!(header.payload_words(), 3);
        let fixture = Fixture {
            header,
            payload: [0x1000, 0x2000, 0x3000],
        };
        let payload_addr = fixture.payload.as_ptr() as usize;
        let mut visited = Vec::new();
        visit_payload_reference_slots(payload_addr, &fixture.header, |addr| visited.push(addr));
        assert_eq!(visited, vec![payload_addr + 16]);
        assert_eq!(fixture.payload, [0x1000, 0x2000, 0x3000]);
    }

    #[test]
    fn byte_buffer_role_supports_25bit_word_counts_skips_scanning_and_allocates_los() {
        #[repr(C)]
        struct Fixture {
            header: ObjectHeader,
            payload: [u64; 4],
        }

        for words in [
            0usize,
            1,
            8192,
            u16::MAX as usize,
            (u16::MAX as usize) + 1,
            200_000,
            MAX_BYTE_BUFFER_WORDS,
        ] {
            let mut header = ObjectHeader::new_byte_buffer(TypeIndex::from_raw(777), words)
                .expect("25-bit word count fits");
            assert_eq!(header.payload_role(), Some(PayloadRole::ByteBuffer));
            assert_eq!(header.payload_words(), words);
            header.gc_meta |= (1 << 31) | 0b111;
            assert_eq!(header.payload_role(), Some(PayloadRole::ByteBuffer));
            assert_eq!(header.payload_words(), words);
            assert_eq!(header.object_size(), ObjectHeader::SIZE + words * 8);
        }
        assert!(
            ObjectHeader::new_byte_buffer(TypeIndex::from_raw(777), MAX_BYTE_BUFFER_WORDS + 1)
                .is_none()
        );

        let fixture = Fixture {
            header: ObjectHeader::new_byte_buffer(TypeIndex::from_raw(777), 4).unwrap(),
            payload: [0x1000, 0x2000, 0x3000, 0x4000],
        };
        let payload_addr = fixture.payload.as_ptr() as usize;
        let mut visited = Vec::new();
        visit_payload_reference_slots(payload_addr, &fixture.header, |addr| visited.push(addr));
        assert!(visited.is_empty());

        let mut heap = gc_init(&GcConfig::default());
        let byte_len = 1024 * 1024 + 37;
        // SAFETY: exclusive operation on `heap`, inspecting and dropping the LOS allocation.
        let op = unsafe { heap.begin_operation() };
        let ptr =
            unsafe { heap.alloc_byte_buffer(TypeIndex::from_raw(42), byte_len) }.expect("LOS buf");
        unsafe {
            ptr.as_ptr().write(0xAB);
            ptr.as_ptr().add(byte_len - 1).write(0xCD);
            let hdr = ObjectHeader::from_payload_ptr(ptr.as_ptr());
            assert_eq!(hdr.payload_role(), Some(PayloadRole::ByteBuffer));
            assert_eq!(hdr.payload_words(), byte_len.div_ceil(8));
            assert_eq!(*ptr.as_ptr(), 0xAB);
            assert_eq!(*ptr.as_ptr().add(byte_len - 1), 0xCD);
        }
        drop(op);
    }
}
