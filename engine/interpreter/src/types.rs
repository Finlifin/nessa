//! Checked runtime type predicates and explicit conversions.

use gc::{MAX_LARGE_TAGGED_WORDS, ObjectHeader, ScanKind};
use nsbc::Instruction;
use runtime::{Number, TaggedValue, TaskId};
use type_pool::{Intrinsic, TypeIndex, TypeKind, TypePool};

use crate::collections::write_u64_atomic;
use crate::{CachedNewObjectMeta, DispatchResult, Vm, VmError, a_fields};

/// Returns `true` ONLY when every possible runtime value of `ty` is mathematically
/// guaranteed to be an inline non-heap immediate (`TaggedValue::is_heap() == false`).
///
/// NEVER returns `true` for `i64`/`u64`/`isize`/`usize`/`f64`/`f32`/`i128`/`u128`,
/// because out-of-57-bit integers, subnormals, and 128-bit values box onto the GC heap.
pub(crate) fn is_type_strictly_leaf(tp: &TypePool, ty: TypeIndex, depth: usize) -> bool {
    if depth >= 32 {
        return false;
    }
    let Some(canon) = tp.canonical_type(ty) else {
        return false;
    };
    if tp.contains_associated_type(canon) {
        return false;
    }
    match &tp.get(canon).kind {
        TypeKind::Intrinsic(intr) => matches!(
            intr,
            Intrinsic::Bool
                | Intrinsic::Char
                | Intrinsic::Unit
                | Intrinsic::NoReturn
                | Intrinsic::Type
                | Intrinsic::U8
                | Intrinsic::U16
                | Intrinsic::U32
                | Intrinsic::I8
                | Intrinsic::I16
                | Intrinsic::I32
        ),
        TypeKind::Enum { variants, .. } => variants.iter().all(|v| v.fields.is_empty()),
        TypeKind::Optional { inner } | TypeKind::EffectQualified { inner, .. } => {
            is_type_strictly_leaf(tp, *inner, depth + 1)
        }
        _ => false,
    }
}

/// Precompute [`ScanKind`] for a canonical `Struct`, `Tuple`, or `Newtype` ordinary object allocation.
///
/// Marks the object `ScanKind::Leaf` ONLY when every field type is strictly non-heap.
pub(crate) fn compute_ordinary_scan_kind(tp: &TypePool, canon_ty: TypeIndex) -> ScanKind {
    if tp.is_reserved_collection_role(canon_ty) || tp.contains_associated_type(canon_ty) {
        return ScanKind::AllTagged;
    }
    let all_non_heap = match &tp.get(canon_ty).kind {
        TypeKind::Struct { fields, .. } => {
            fields.iter().all(|f| is_type_strictly_leaf(tp, f.ty, 0))
        }
        TypeKind::Tuple { elements } => elements.iter().all(|&t| is_type_strictly_leaf(tp, t, 0)),
        TypeKind::Newtype { inner, .. } => is_type_strictly_leaf(tp, *inner, 0),
        _ => false,
    };
    if all_non_heap {
        ScanKind::Leaf
    } else {
        ScanKind::AllTagged
    }
}

fn compute_aggregate_scan_kind(tp: &TypePool, canon_ty: TypeIndex) -> ScanKind {
    match &tp.get(canon_ty).kind {
        TypeKind::Struct { .. } if tp.is_reserved_collection_role(canon_ty) => {
            match tp.checked_collection_role(canon_ty) {
                Ok(Some(type_pool::CollectionRole::List | type_pool::CollectionRole::Map)) => {
                    ScanKind::Slot2Only
                }
                Ok(Some(type_pool::CollectionRole::Bytes)) => ScanKind::Slot3Only,
                Ok(Some(type_pool::CollectionRole::MapBuffer)) => ScanKind::MapBuffer,
                _ => ScanKind::AllTagged,
            }
        }
        TypeKind::Struct { .. } | TypeKind::Tuple { .. } | TypeKind::Newtype { .. } => {
            compute_ordinary_scan_kind(tp, canon_ty)
        }
        TypeKind::Future { .. } => ScanKind::Leaf,
        TypeKind::Enum { variants, .. } => {
            if !tp.contains_associated_type(canon_ty)
                && variants
                    .iter()
                    .all(|v| v.fields.iter().all(|f| is_type_strictly_leaf(tp, f.ty, 0)))
            {
                ScanKind::Leaf
            } else {
                ScanKind::SkipFirstWord
            }
        }
        _ => ScanKind::AllTagged,
    }
}

impl Vm {
    fn closure_type(&self, payload: *const u8, words: usize) -> Result<Option<TypeIndex>, VmError> {
        if words < 2 {
            return Err(VmError::TypeError);
        }
        // SAFETY: callers hold an execution operation and root the live closure;
        // the validated header guarantees two initialized metadata words.
        let (id, captures) = unsafe {
            (
                payload.cast::<u64>().read(),
                payload.cast::<u64>().add(1).read(),
            )
        };
        let id = u32::try_from(id).map_err(|_| VmError::TypeError)?;
        let captures = usize::try_from(captures).map_err(|_| VmError::TypeError)?;
        if captures != words - 2 {
            return Err(VmError::TypeError);
        }
        let function = self
            .shared
            .bytecode
            .try_get_function(nsbc::FuncId(id))
            .ok_or(VmError::InvalidFunction(nsbc::FuncId(id)))?;
        self.check_capture_abi(nsbc::FuncId(id), captures)?;
        if function.function_type == TypeIndex::INVALID {
            return Ok(None);
        }
        let ty = self.canonical_type(function.function_type)?;
        let param_len = {
            let tp = self.type_pool_read();
            let TypeKind::Function { params, .. } = &tp.get(ty).kind else {
                return Err(VmError::InvalidType(ty));
            };
            params.len()
        };
        if param_len != function.abi.logical_parameter_count() {
            return Err(VmError::TypeError);
        }
        Ok(Some(ty))
    }

    /// Construct a pool-local descriptor, checking metadata and transparent aliases.
    pub(crate) fn type_value(&self, ty: TypeIndex) -> Result<TaggedValue, VmError> {
        let ty = self.canonical_type(ty)?;
        TaggedValue::from_type(ty).ok_or(VmError::InvalidType(ty))
    }

    pub(crate) fn reflected_type(&self, value: TaggedValue) -> Result<TypeIndex, VmError> {
        let ty = match self.value_type(value)? {
            Some(ty) => ty,
            None => self.type_pool_read().null_type(),
        };
        self.canonical_type(ty)
    }

    #[inline]
    fn cached_pool_len(&self) -> usize {
        let len = self.sync_meta_cache().pool_len;
        if len != 0 {
            return len;
        }
        let actual = self.type_pool_read().len();
        self.sync_meta_cache().pool_len = actual;
        actual
    }

    #[inline]
    pub(crate) fn cached_type_op_kind(&self, canonical: TypeIndex) -> crate::CachedTypeOpKind {
        if let Some(intr) = Intrinsic::from_type_index(canonical) {
            return match intr {
                Intrinsic::Any => crate::CachedTypeOpKind::Any,
                Intrinsic::NoReturn => crate::CachedTypeOpKind::NoReturn,
                other => crate::CachedTypeOpKind::Intrinsic(other),
            };
        }
        let raw = canonical.as_u32() as usize;
        if let Some(Some(kind)) = self.sync_meta_cache().type_op_kinds.get(raw).copied() {
            return kind;
        }
        let kind = {
            let tp = self.type_pool_read();
            match &tp.get(canonical).kind {
                TypeKind::Intrinsic(Intrinsic::Any) => crate::CachedTypeOpKind::Any,
                TypeKind::Intrinsic(Intrinsic::NoReturn) => crate::CachedTypeOpKind::NoReturn,
                TypeKind::Intrinsic(intr) => crate::CachedTypeOpKind::Intrinsic(*intr),
                TypeKind::Optional { inner } => crate::CachedTypeOpKind::Optional(*inner),
                TypeKind::EffectQualified { inner, .. } => {
                    crate::CachedTypeOpKind::EffectQualified(*inner)
                }
                TypeKind::ErrorQualified { .. } => crate::CachedTypeOpKind::ErrorQualified,
                TypeKind::Struct { fields, .. } => match tp.checked_collection_role(canonical) {
                    Ok(Some(type_pool::CollectionRole::List | type_pool::CollectionRole::Map)) => {
                        crate::CachedTypeOpKind::Collection3Word
                    }
                    Ok(None) => match u16::try_from(fields.len()) {
                        Ok(expected_words) => {
                            crate::CachedTypeOpKind::PlainStruct { expected_words }
                        }
                        Err(_) => crate::CachedTypeOpKind::Slow,
                    },
                    _ => crate::CachedTypeOpKind::Slow,
                },
                _ => crate::CachedTypeOpKind::Slow,
            }
        };
        if raw < 1_048_576 {
            let mut cache = self.sync_meta_cache();
            if cache.type_op_kinds.len() <= raw {
                cache.type_op_kinds.resize(raw + 1, None);
            }
            cache.type_op_kinds[raw] = Some(kind);
        }
        kind
    }

    pub(super) fn canonical_type(&self, ty: TypeIndex) -> Result<TypeIndex, VmError> {
        if ty.as_u32() < Intrinsic::COUNT as u32 {
            return Ok(ty);
        }
        let raw = ty.as_u32() as usize;
        if let Some(Some(cached)) = self.sync_meta_cache().canonical_types.get(raw).copied() {
            return Ok(cached);
        }
        let canonical = {
            let tp = self.type_pool_read();
            let canonical = tp.canonical_type(ty).ok_or(VmError::InvalidType(ty))?;
            // Declarations can hold symbolic associated types, but runtime values
            // and conversions require their concrete implementation bindings.
            if tp.contains_associated_type(canonical) {
                return Err(VmError::InvalidType(ty));
            }
            canonical
        };
        if raw < 1_048_576 {
            let mut cache = self.sync_meta_cache();
            if cache.canonical_types.len() <= raw {
                cache.canonical_types.resize(raw + 1, None);
            }
            cache.canonical_types[raw] = Some(canonical);
        }
        Ok(canonical)
    }

    pub(crate) fn cached_heap_type_meta(
        &self,
        heap_type: TypeIndex,
    ) -> Result<crate::CachedHeapTypeMeta, VmError> {
        let raw = heap_type.as_u32() as usize;
        if let Some(Some(meta)) = self.sync_meta_cache().heap_type_meta.get(raw).copied() {
            return Ok(meta);
        }
        let meta = {
            let tp = self.type_pool_read();
            if tp.as_intrinsic(heap_type).is_some() {
                crate::CachedHeapTypeMeta::Slow
            } else {
                match &tp.get(heap_type).kind {
                    TypeKind::Struct { fields, .. } => {
                        match tp
                            .checked_collection_role(heap_type)
                            .map_err(|_| VmError::TypeError)?
                        {
                            Some(
                                role @ (type_pool::CollectionRole::List
                                | type_pool::CollectionRole::Map),
                            ) => crate::CachedHeapTypeMeta::Collection(role),
                            Some(_) => crate::CachedHeapTypeMeta::Slow,
                            None => match u16::try_from(fields.len()) {
                                Ok(expected_words) => {
                                    crate::CachedHeapTypeMeta::PlainStruct { expected_words }
                                }
                                Err(_) => crate::CachedHeapTypeMeta::Slow,
                            },
                        }
                    }
                    TypeKind::Newtype { .. } | TypeKind::Future { .. } => {
                        crate::CachedHeapTypeMeta::SingleWord
                    }
                    _ => crate::CachedHeapTypeMeta::Slow,
                }
            }
        };
        if raw < 1_048_576 {
            let mut cache = self.sync_meta_cache();
            if cache.heap_type_meta.len() <= raw {
                cache.heap_type_meta.resize(raw + 1, None);
            }
            cache.heap_type_meta[raw] = Some(meta);
        }
        Ok(meta)
    }

    /// Cached O(1) `ScanKind` lookup for a canonical heap `TypeIndex`.
    #[inline]
    pub(crate) fn cached_type_scan_kind(&self, canon_ty: TypeIndex) -> ScanKind {
        let raw = canon_ty.as_u32() as usize;
        if let Some(Some(kind)) = self.sync_meta_cache().type_scan_kinds.get(raw).copied() {
            return kind;
        }
        let kind = {
            let tp = self.type_pool_read();
            compute_aggregate_scan_kind(&tp, canon_ty)
        };
        if raw < 1_048_576 {
            let mut cache = self.sync_meta_cache();
            if cache.type_scan_kinds.len() <= raw {
                cache.type_scan_kinds.resize(raw + 1, None);
            }
            cache.type_scan_kinds[raw] = Some(kind);
        }
        kind
    }

    /// Cached O(1) lookup for `Opcode::NewObject` (canonical type, payload words, and `ScanKind`),
    /// avoiding `type_pool_read()` locking on every struct/tuple/newtype allocation.
    #[inline]
    pub(crate) fn cached_new_object_meta(&self, raw_ty: TypeIndex) -> CachedNewObjectMeta {
        let raw = raw_ty.as_u32() as usize;
        if let Some(Some(meta)) = self.sync_meta_cache().new_object_meta.get(raw).copied() {
            return meta;
        }
        let meta = {
            let tp = self.type_pool_read();
            match tp.canonical_type(raw_ty) {
                None => CachedNewObjectMeta::TypeError,
                Some(canon_ty) => {
                    if tp.is_reserved_collection_role(canon_ty) {
                        CachedNewObjectMeta::TypeError
                    } else {
                        let words = match &tp.get(canon_ty).kind {
                            TypeKind::Struct { fields, .. } => Some(fields.len()),
                            TypeKind::Tuple { elements } => Some(elements.len()),
                            TypeKind::Newtype { .. } => Some(1),
                            _ => None,
                        };
                        match words {
                            None => CachedNewObjectMeta::TypeError,
                            Some(w) if w > MAX_LARGE_TAGGED_WORDS => {
                                CachedNewObjectMeta::ObjectTooLarge
                            }
                            Some(words) => {
                                let scan_kind = compute_aggregate_scan_kind(&tp, canon_ty);
                                CachedNewObjectMeta::Ready {
                                    canon_ty,
                                    words,
                                    scan_kind,
                                }
                            }
                        }
                    }
                }
            }
        };
        if raw < 1_048_576 {
            let mut cache = self.sync_meta_cache();
            if cache.new_object_meta.len() <= raw {
                cache.new_object_meta.resize(raw + 1, None);
            }
            cache.new_object_meta[raw] = Some(meta);
        }
        meta
    }

    /// Check whether all field types in `types` are strictly guaranteed non-heap immediates.
    pub(crate) fn all_types_strictly_leaf(&self, types: &[TypeIndex]) -> bool {
        let tp = self.type_pool_read();
        types.iter().all(|&ty| is_type_strictly_leaf(&tp, ty, 0))
    }

    /// Non-allocating fast check matching `assert_value_type` for exact/immediate/nominal cases.
    ///
    /// Returns `Some(Ok(value))` when `value` already satisfies `target` with zero heap
    /// allocation, `Some(Err(e))` on immediate error, or `None` when the full allocating
    /// `assert_value_type` path is required.
    #[inline]
    pub(crate) fn try_assert_value_type_no_alloc(
        &self,
        value: TaggedValue,
        target: TypeIndex,
    ) -> Option<Result<TaggedValue, VmError>> {
        self.try_assert_value_type_no_alloc_depth(value, target, 0)
    }

    fn try_assert_value_type_no_alloc_depth(
        &self,
        value: TaggedValue,
        target: TypeIndex,
        depth: usize,
    ) -> Option<Result<TaggedValue, VmError>> {
        if depth >= crate::error_values::MAX_VALUE_DEPTH {
            return Some(Err(VmError::TypeError));
        }
        let canonical = match self.canonical_type(target) {
            Ok(ty) => ty,
            Err(err) => return Some(Err(err)),
        };
        if Self::value_is_exact_intrinsic_fast(value, canonical) {
            return Some(Ok(value));
        }
        match self.cached_type_op_kind(canonical) {
            crate::CachedTypeOpKind::Any
                if !value.is_heap() && value.as_enum().is_none() && value.as_type().is_none() =>
            {
                if value.fast_scalar_intrinsic().is_some() || value.is_null() {
                    return Some(Ok(value));
                }
            }
            crate::CachedTypeOpKind::PlainStruct { expected_words } => {
                if let Some(ptr) = value.as_heap_ptr() {
                    // SAFETY: caller holds mutator operation and `value` is rooted.
                    let header = unsafe { ObjectHeader::from_payload_ptr(ptr) };
                    if header.is_ordinary() && header.payload_words() == expected_words as usize {
                        let same = if header.type_index == canonical {
                            true
                        } else {
                            match self.canonical_type(header.type_index) {
                                Ok(h) => h == canonical,
                                Err(err) => return Some(Err(err)),
                            }
                        };
                        if same {
                            return Some(Ok(value));
                        }
                    }
                }
            }
            crate::CachedTypeOpKind::Collection3Word => {
                if let Some(ptr) = value.as_heap_ptr() {
                    // SAFETY: caller holds mutator operation and `value` is rooted.
                    let header = unsafe { ObjectHeader::from_payload_ptr(ptr) };
                    if header.is_ordinary() && header.payload_words() == 3 {
                        let same = if header.type_index == canonical {
                            true
                        } else {
                            match self.canonical_type(header.type_index) {
                                Ok(h) => h == canonical,
                                Err(err) => return Some(Err(err)),
                            }
                        };
                        if same {
                            return Some(Ok(value));
                        }
                    }
                }
            }
            crate::CachedTypeOpKind::Optional(inner) => {
                if value.is_null() {
                    return match self.canonical_type(inner) {
                        Ok(_) => Some(Ok(value)),
                        Err(err) => Some(Err(err)),
                    };
                }
                return self.try_assert_value_type_no_alloc_depth(value, inner, depth + 1);
            }
            crate::CachedTypeOpKind::EffectQualified(inner) => {
                return self.try_assert_value_type_no_alloc_depth(value, inner, depth + 1);
            }
            _ => {}
        }
        None
    }

    /// Only called with rooted VM values inside the execution operation.
    pub(super) fn value_type(&self, value: TaggedValue) -> Result<Option<TypeIndex>, VmError> {
        self.value_type_depth(value, 0)
    }

    pub(super) fn value_type_depth(
        &self,
        value: TaggedValue,
        depth: usize,
    ) -> Result<Option<TypeIndex>, VmError> {
        if depth >= crate::error_values::MAX_VALUE_DEPTH {
            return Err(VmError::TypeError);
        }
        if let Some(intr) = value.fast_scalar_intrinsic() {
            return Ok(Some(intr.type_index()));
        }
        if value.is_null() {
            return Ok(None);
        }
        if let Some(ty) = value.as_type() {
            self.canonical_type(ty)?;
            return Ok(Some(Intrinsic::Type.type_index()));
        }
        if value.as_enum().is_some() {
            return self
                .enum_layout(value)
                .map(|layout| layout.map(|layout| layout.ty));
        }
        if let Some(layout) = self.error_layout(value, depth)? {
            return Ok(Some(layout.ty));
        }
        if let Some(pointer) = value.as_heap_ptr() {
            // SAFETY: the caller holds the operation and the source register
            // roots this live object. No collection occurs during inspection.
            let header = unsafe { ObjectHeader::from_payload_ptr(pointer) };
            if header.type_index == Intrinsic::Str.type_index()
                && header.payload_role() == Some(gc::PayloadRole::ExternalRc)
            {
                return if crate::builtin_ctx::with_heap_string_str(value, |_| ()).is_some() {
                    Ok(Some(Intrinsic::Str.type_index()))
                } else {
                    Err(VmError::TypeError)
                };
            }
            if !header.is_ordinary() {
                return Err(VmError::TypeError);
            }
            let heap_type = self.canonical_type(header.type_index)?;
            match self.cached_heap_type_meta(heap_type)? {
                crate::CachedHeapTypeMeta::Collection(_) => return Ok(Some(heap_type)),
                crate::CachedHeapTypeMeta::PlainStruct { expected_words } => {
                    return if header.payload_words() == expected_words as usize {
                        Ok(Some(heap_type))
                    } else {
                        Err(VmError::TypeError)
                    };
                }
                crate::CachedHeapTypeMeta::SingleWord => {
                    return if header.payload_words() == 1 {
                        Ok(Some(heap_type))
                    } else {
                        Err(VmError::TypeError)
                    };
                }
                crate::CachedHeapTypeMeta::Slow => {}
            }
            let (intrinsic_kind, is_enum, collection_role) = {
                let tp = self.type_pool_read();
                let intrinsic_kind = tp.as_intrinsic(heap_type);
                let collection_role = tp
                    .checked_collection_role(heap_type)
                    .map_err(|_| VmError::TypeError)?;
                if let TypeKind::Struct { fields, .. } = &tp.get(heap_type).kind
                    && collection_role.is_none()
                    && header.payload_words() != fields.len()
                {
                    return Err(VmError::TypeError);
                }
                if matches!(
                    tp.get(heap_type).kind,
                    TypeKind::Newtype { .. } | TypeKind::Future { .. }
                ) && header.payload_words() != 1
                {
                    return Err(VmError::TypeError);
                }
                let is_enum = matches!(tp.get(heap_type).kind, TypeKind::Enum { .. });
                (intrinsic_kind, is_enum, collection_role)
            };
            match collection_role {
                Some(type_pool::CollectionRole::Bytes) => {
                    self.bytes_layout(value)?;
                }
                Some(
                    type_pool::CollectionRole::Buffer
                    | type_pool::CollectionRole::MapBuffer
                    | type_pool::CollectionRole::BytesBuffer,
                ) => {
                    return Err(VmError::TypeError);
                }
                _ => {}
            }
            if let Some(kind) = intrinsic_kind {
                if kind.is_numeric() {
                    // SAFETY: live ordinary object, retained in caller roots.
                    if unsafe { Number::from_tagged(value) }.is_none() {
                        return Err(VmError::TypeError);
                    }
                } else if kind == Intrinsic::Str {
                    if crate::builtin_ctx::with_heap_string_str(value, |_| ()).is_none() {
                        return Err(VmError::TypeError);
                    }
                } else if kind == Intrinsic::Continuation {
                    if header.payload_words() != 1 {
                        return Err(VmError::TypeError);
                    }
                } else if kind != Intrinsic::Closure {
                    return Err(VmError::TypeError);
                }
            }
            if header.type_index == Intrinsic::Closure.type_index() {
                return self
                    .closure_type(pointer, header.payload_words())
                    .map(|signature| Some(signature.unwrap_or(Intrinsic::Closure.type_index())));
            }
            if is_enum {
                return self
                    .enum_layout(value)
                    .map(|layout| layout.map(|layout| layout.ty));
            }
            Ok(Some(heap_type))
        } else {
            Err(VmError::TypeError)
        }
    }

    pub(super) fn value_matches_type(
        &self,
        value: TaggedValue,
        target: TypeIndex,
        depth: usize,
    ) -> Result<bool, VmError> {
        let pool_len = self.cached_pool_len();
        if depth >= pool_len || depth >= crate::error_values::MAX_VALUE_DEPTH {
            return Err(VmError::InvalidType(target));
        }
        let target = self.canonical_type(target)?;
        if Self::value_is_exact_intrinsic_fast(value, target) {
            if target == Intrinsic::Str.type_index()
                && crate::builtin_ctx::with_heap_string_str(value, |_| ()).is_none()
            {
                return Err(VmError::TypeError);
            }
            return Ok(true);
        }
        match self.cached_type_op_kind(target) {
            crate::CachedTypeOpKind::NoReturn => {
                self.error_layout(value, depth)?;
                return Ok(false);
            }
            crate::CachedTypeOpKind::Optional(inner) => {
                if value.is_null() {
                    self.canonical_type(inner)?;
                    return Ok(true);
                }
                return self.value_matches_type(value, inner, depth + 1);
            }
            crate::CachedTypeOpKind::EffectQualified(inner) => {
                return self.value_matches_type(value, inner, depth + 1);
            }
            crate::CachedTypeOpKind::PlainStruct { expected_words } => {
                if let Some(ptr) = value.as_heap_ptr() {
                    // SAFETY: caller holds mutator operation and `value` is rooted.
                    let header = unsafe { ObjectHeader::from_payload_ptr(ptr) };
                    if header.is_ordinary()
                        && (header.type_index == target
                            || self.canonical_type(header.type_index)? == target)
                    {
                        if header.payload_words() != expected_words as usize {
                            return Err(VmError::TypeError);
                        }
                        return Ok(true);
                    }
                }
            }
            crate::CachedTypeOpKind::Collection3Word => {
                if let Some(ptr) = value.as_heap_ptr() {
                    // SAFETY: caller holds mutator operation and `value` is rooted.
                    let header = unsafe { ObjectHeader::from_payload_ptr(ptr) };
                    if header.is_ordinary()
                        && header.payload_words() == 3
                        && (header.type_index == target
                            || self.canonical_type(header.type_index)? == target)
                    {
                        return Ok(true);
                    }
                }
            }
            _ => {}
        }
        let envelope = self.error_layout(value, depth)?;
        let target_kind = self.type_pool_read().get(target).kind.clone();
        match target_kind {
            TypeKind::Intrinsic(Intrinsic::Any) => {
                self.value_type_depth(value, depth + 1)?;
                Ok(true)
            }
            TypeKind::Intrinsic(Intrinsic::NoReturn) => Ok(false),
            TypeKind::Optional { inner } => {
                if value.is_null() {
                    Ok(true)
                } else {
                    self.value_matches_type(value, inner, depth + 1)
                }
            }
            TypeKind::EffectQualified { inner, .. } => {
                self.value_matches_type(value, inner, depth + 1)
            }
            TypeKind::ErrorQualified { .. } => {
                let Some(layout) = envelope else {
                    return Ok(false);
                };
                let (inner, members) = self.error_shape(target)?;
                if layout.tag == type_pool::TypeId::ZERO {
                    self.value_matches_type(layout.payload, inner, depth + 1)
                } else {
                    let concrete = self
                        .type_pool_read()
                        .lookup_by_id(layout.tag)
                        .ok_or(VmError::TypeError)?;
                    self.error_member(concrete, &members)
                }
            }
            TypeKind::Trait { .. } => {
                let Some(actual) = self.value_type(value)? else {
                    return Ok(false);
                };
                if let Some(scope) = self.worker.type_query_scope {
                    return self
                        .type_pool_read()
                        .has_trait_impl_scoped(actual, target, scope)
                        .map_err(VmError::TraitLookup);
                }
                // Legacy bytecode and host queries have no lexical authority.
                // Do not silently reinterpret a scoped proof as a global one.
                let actual = self.canonical_type(actual)?;
                let tp = self.type_pool_read();
                if tp.trait_impls_snapshot().iter().any(|record| {
                    record.visible_scope.is_some()
                        && tp.canonical_type(record.implementor) == Some(actual)
                        && tp.canonical_type(record.trait_type) == Some(target)
                }) {
                    return Err(VmError::MissingTraitContext);
                }
                Ok(tp.has_trait_impl(actual, target))
            }
            TypeKind::Function { .. } => {
                Ok(self
                    .value_type_depth(value, depth + 1)?
                    .is_some_and(|actual| {
                        self.type_pool_read()
                            .is_gradually_consistent(actual, target)
                    }))
            }
            TypeKind::Future { .. } => {
                Ok(self
                    .value_type_depth(value, depth + 1)?
                    .is_some_and(|actual| {
                        let tp = self.type_pool_read();
                        matches!(tp.get(actual).kind, TypeKind::Future { .. })
                            && (tp.is_subtype(actual, target)
                                || tp.is_gradually_consistent(actual, target))
                    }))
            }
            TypeKind::Tuple { elements } => {
                let values = match self.tuple_values(value) {
                    Ok(values) => values,
                    Err(VmError::TypeError) => return Ok(false),
                    Err(error) => return Err(error),
                };
                if values.len() != elements.len() {
                    return Ok(false);
                }
                for (&value, &expected) in values.iter().zip(&elements) {
                    if !self.value_matches_type(value, expected, depth + 1)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(self
                .value_type_depth(value, depth + 1)?
                .is_some_and(|actual| {
                    actual == target
                        || (actual.as_u32() <= Intrinsic::F64.type_index().as_u32()
                            && target.as_u32() <= Intrinsic::F64.type_index().as_u32()
                            && self.type_pool_read().is_subtype(actual, target))
                })),
        }
    }

    /// Check a gradual boundary and preserve the requested representation.
    pub(super) fn assert_value_type(
        &mut self,
        value: TaggedValue,
        target: TypeIndex,
    ) -> Result<TaggedValue, VmError> {
        self.assert_value_type_depth(value, target, 0)
    }

    #[inline]
    pub(crate) fn value_is_exact_intrinsic_fast(value: TaggedValue, target: TypeIndex) -> bool {
        if let Some(intr) = value.fast_scalar_intrinsic() {
            return intr.type_index() == target;
        }
        if let Some(ptr) = value.as_heap_ptr() {
            // SAFETY: caller holds a mutator operation and `value` is a live VM value.
            let header = unsafe { ObjectHeader::from_payload_ptr(ptr) };
            if target == Intrinsic::Str.type_index() {
                return header.type_index == Intrinsic::Str.type_index()
                    && crate::builtin_ctx::with_heap_string_str(value, |_| ()).is_some();
            }
            if target == Intrinsic::F64.type_index() {
                return header.is_ordinary()
                    && header.payload_words() == 1
                    && header.type_index == Intrinsic::F64.type_index();
            }
        }
        false
    }

    fn assert_value_type_depth(
        &mut self,
        value: TaggedValue,
        target: TypeIndex,
        depth: usize,
    ) -> Result<TaggedValue, VmError> {
        if depth >= crate::error_values::MAX_VALUE_DEPTH {
            return Err(VmError::TypeError);
        }
        let canonical = self.canonical_type(target)?;
        if Self::value_is_exact_intrinsic_fast(value, canonical) {
            return Ok(value);
        }
        match self.cached_type_op_kind(canonical) {
            crate::CachedTypeOpKind::Any
                if !value.is_heap() && value.as_enum().is_none() && value.as_type().is_none() =>
            {
                if value.fast_scalar_intrinsic().is_some() || value.is_null() {
                    return Ok(value);
                }
            }
            crate::CachedTypeOpKind::PlainStruct { expected_words } => {
                if let Some(ptr) = value.as_heap_ptr() {
                    // SAFETY: caller holds mutator operation and `value` is rooted.
                    let header = unsafe { ObjectHeader::from_payload_ptr(ptr) };
                    if header.is_ordinary()
                        && header.payload_words() == expected_words as usize
                        && (header.type_index == canonical
                            || self.canonical_type(header.type_index)? == canonical)
                    {
                        return Ok(value);
                    }
                }
            }
            crate::CachedTypeOpKind::Collection3Word => {
                if let Some(ptr) = value.as_heap_ptr() {
                    // SAFETY: caller holds mutator operation and `value` is rooted.
                    let header = unsafe { ObjectHeader::from_payload_ptr(ptr) };
                    if header.is_ordinary()
                        && header.payload_words() == 3
                        && (header.type_index == canonical
                            || self.canonical_type(header.type_index)? == canonical)
                    {
                        return Ok(value);
                    }
                }
            }
            crate::CachedTypeOpKind::ErrorQualified => {
                return self.assert_error(value, canonical, depth);
            }
            crate::CachedTypeOpKind::Optional(inner) => {
                if value.is_null() {
                    self.canonical_type(inner)?;
                    return Ok(value);
                }
                return self.assert_value_type_depth(value, inner, depth + 1);
            }
            crate::CachedTypeOpKind::EffectQualified(inner) => {
                return self.assert_value_type_depth(value, inner, depth + 1);
            }
            _ => {}
        }
        if !self.value_matches_type(value, canonical, depth)? {
            return Err(VmError::TypeError);
        }
        self.cast_value(value, canonical, depth)
    }

    pub(super) fn cast_value(
        &mut self,
        value: TaggedValue,
        target: TypeIndex,
        depth: usize,
    ) -> Result<TaggedValue, VmError> {
        let pool_len = self.cached_pool_len();
        if depth >= pool_len || depth >= crate::error_values::MAX_VALUE_DEPTH {
            return Err(VmError::InvalidType(target));
        }
        let target = self.canonical_type(target)?;
        if Self::value_is_exact_intrinsic_fast(value, target) {
            return Ok(value);
        }
        match self.cached_type_op_kind(target) {
            crate::CachedTypeOpKind::Intrinsic(kind) if kind.is_numeric() => {
                if let Some(number) = value.as_inline_number() {
                    return self.typed_number_value(number.cast_to(kind)?, kind);
                }
            }
            crate::CachedTypeOpKind::PlainStruct { expected_words } => {
                if let Some(ptr) = value.as_heap_ptr() {
                    // SAFETY: caller holds mutator operation and `value` is rooted.
                    let header = unsafe { ObjectHeader::from_payload_ptr(ptr) };
                    if header.is_ordinary()
                        && header.payload_words() == expected_words as usize
                        && (header.type_index == target
                            || self.canonical_type(header.type_index)? == target)
                    {
                        return Ok(value);
                    }
                }
            }
            crate::CachedTypeOpKind::Collection3Word => {
                if let Some(ptr) = value.as_heap_ptr() {
                    // SAFETY: caller holds mutator operation and `value` is rooted.
                    let header = unsafe { ObjectHeader::from_payload_ptr(ptr) };
                    if header.is_ordinary()
                        && header.payload_words() == 3
                        && (header.type_index == target
                            || self.canonical_type(header.type_index)? == target)
                    {
                        return Ok(value);
                    }
                }
            }
            crate::CachedTypeOpKind::ErrorQualified => {
                return self.convert_error(value, target, depth);
            }
            crate::CachedTypeOpKind::Optional(inner) => {
                if value.is_null() {
                    self.canonical_type(inner)?;
                    return Ok(value);
                }
                return self.cast_value(value, inner, depth + 1);
            }
            crate::CachedTypeOpKind::EffectQualified(inner) => {
                return self.cast_value(value, inner, depth + 1);
            }
            _ => {}
        }
        let target_kind = self.type_pool_read().get(target).kind.clone();
        if let Some(layout) = self.error_layout(value, depth)? {
            if target == Intrinsic::Any.type_index() {
                return Ok(value);
            }
            if layout.tag != type_pool::TypeId::ZERO {
                return Err(VmError::TypeError);
            }
            return self.cast_value(layout.payload, target, depth + 1);
        }
        if target != Intrinsic::Any.type_index()
            && let Some(actual) = self.value_type_depth(value, depth + 1)?
            && actual != target
        {
            let maybe_newtype_inner = match self.type_pool_read().get(actual).kind {
                TypeKind::Newtype { inner, .. } => Some(inner),
                _ => None,
            };
            if let Some(inner) = maybe_newtype_inner
                && self.canonical_type(inner)? == target
            {
                return self.load_field_value(value, 0);
            }
        }
        match target_kind {
            TypeKind::Intrinsic(kind) if kind.is_numeric() => {
                // SAFETY: the source register keeps value rooted until this
                // scalar snapshot has been read. Allocation follows the read.
                let number = unsafe { Number::from_tagged(value) }.ok_or(VmError::TypeError)?;
                self.typed_number_value(number.cast_to(kind)?, kind)
            }
            TypeKind::Newtype { inner, .. } => {
                if self.value_matches_type(value, target, depth)? {
                    return Ok(value);
                }
                if !self.value_matches_type(value, inner, depth + 1)? {
                    return Err(VmError::TypeError);
                }
                let root = self.worker_roots().temporary_values.borrow().len();
                self.with_temporary_roots(&[value], |vm| {
                    let value = vm.worker_roots().temporary_values.borrow()[root];
                    let inner_val = vm.assert_value_type_depth(value, inner, depth + 1)?;
                    let inner_root = vm.worker_roots().temporary_values.borrow().len();
                    vm.with_temporary_roots(&[inner_val], |vm| {
                        let scan_kind = vm.cached_type_scan_kind(target);
                        // SAFETY: execution operation is active and inner_val is rooted in
                        // temporary_values across allocation. Single payload word is overwritten below.
                        let ptr = unsafe {
                            vm.worker
                                .heap
                                .alloc_object_with_scan_uninit(target, 1, scan_kind)
                        }
                        .ok_or(VmError::OutOfMemory)?;
                        let rooted_inner = vm.worker_roots().temporary_values.borrow()[inner_root];
                        write_u64_atomic(ptr.as_ptr().cast::<u64>(), 0, rooted_inner.raw());
                        // SAFETY: `ptr` points to a fresh, fully initialized 1-word heap object.
                        Ok(unsafe { TaggedValue::from_heap_ptr(ptr.as_ptr()) })
                    })
                })
            }
            TypeKind::Tuple { elements } => self.cast_tuple(value, target, &elements, depth + 1),
            TypeKind::Optional { inner } if !value.is_null() => {
                self.cast_value(value, inner, depth + 1)
            }
            TypeKind::EffectQualified { inner, .. } => self.cast_value(value, inner, depth + 1),
            _ if self.value_matches_type(value, target, depth)? => Ok(value),
            _ => Err(VmError::TypeError),
        }
    }

    /// Numeric casts preserve the concrete target type even for small values.
    /// Inline immediate tags preserve exact width; out-of-57-bit `usize`/`isize`
    /// and 128-bit values fall back to heap boxes.
    #[inline]
    pub(crate) fn typed_number_value(
        &mut self,
        number: Number,
        kind: Intrinsic,
    ) -> Result<TaggedValue, VmError> {
        if let Some(inline_val) = TaggedValue::try_from_typed_scalar(kind, number) {
            return Ok(inline_val);
        }
        if matches!(
            kind,
            Intrinsic::I64 | Intrinsic::U64 | Intrinsic::I128 | Intrinsic::U128 | Intrinsic::F64
        ) {
            return self.number_value(number);
        }
        let bits = match number {
            Number::I64(value) => value as u64,
            Number::U64(value) => value,
            Number::F64(value) => value.to_bits(),
            _ => return Err(VmError::TypeError),
        };
        // SAFETY: the execution operation is active and number is an owned
        // scalar. Boxed scalars are pure `ScanKind::Leaf` and overwritten below.
        let payload = unsafe {
            self.worker
                .heap
                .alloc_object_with_scan_uninit(kind.type_index(), 1, ScanKind::Leaf)
        }
        .ok_or(VmError::OutOfMemory)?;
        unsafe {
            payload.as_ptr().cast::<u64>().write(bits);
            Ok(TaggedValue::from_heap_ptr(payload.as_ptr()))
        }
    }

    pub(crate) fn dispatch_type_operation(
        &mut self,
        task: TaskId,
        instruction: Instruction,
    ) -> DispatchResult {
        let (destination, source, index) = a_fields(&instruction);
        let Some(task_ref) = self.task_ref(task) else {
            return DispatchResult::Error(VmError::InvalidTask);
        };
        let value = task_ref.registers.get(source);
        let target = match self.a_type_operand(instruction.amode, index) {
            Ok(ty) => ty,
            Err(error) => return DispatchResult::Error(error),
        };
        let result = if instruction.opcode == nsbc::Opcode::TypeCheck {
            self.value_matches_type(value, target, 0)
                .map(TaggedValue::from_bool)
        } else if instruction.opcode == nsbc::Opcode::TypeAssert {
            self.assert_value_type(value, target)
        } else {
            // Validate metadata independently: safe casts suppress value
            // mismatches, never malformed targets or allocation failures.
            if let Err(error) = self.canonical_type(target) {
                return DispatchResult::Error(error);
            }
            match self.cast_value(value, target, 0) {
                Err(VmError::TypeError | VmError::NumericOverflow)
                    if instruction.opcode == nsbc::Opcode::TypeCastSafe =>
                {
                    Ok(TaggedValue::NULL)
                }
                result => result,
            }
        };
        match result {
            Ok(value) => {
                if let Some(t) = self.task_mut(task) {
                    t.registers.set(destination, value);
                    DispatchResult::Continue
                } else {
                    DispatchResult::Error(VmError::InvalidTask)
                }
            }
            Err(error) => DispatchResult::Error(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use nsbc::{AddrMode, Constant, Opcode, Reg};
    use runtime::Number;

    use super::*;

    fn apply(
        opcode: Opcode,
        constant: Constant,
        target: TypeIndex,
    ) -> (crate::tests::TestVm, TaskId, DispatchResult) {
        let mut vm = crate::tests::make_vm();
        let index = vm.push_constant(&constant).unwrap();
        let task = vm.spawn_root(nsbc::FuncId(0));
        let value = vm.roots().constants.read(0).get(index);
        vm.task_mut(task).unwrap().registers.set(Reg(0), value);
        let result = vm.dispatch_type_operation(
            task,
            Instruction::a_type(
                opcode,
                AddrMode::Imm,
                Reg(1),
                Reg(0),
                target.as_u32() as u16,
            ),
        );
        (vm, task, result)
    }

    #[test]
    fn type_checks_use_actual_value_categories() {
        for (constant, target, expected) in [
            (Constant::Int(42), Intrinsic::Bool, false),
            (Constant::Int(42), Intrinsic::I64, true),
            (Constant::Str("a".into()), Intrinsic::Str, true),
            (Constant::Str("a".into()), Intrinsic::I64, false),
            (Constant::UInt128(u128::MAX), Intrinsic::U128, true),
            (Constant::UInt128(u128::MAX), Intrinsic::I64, false),
            (Constant::Float(0.1), Intrinsic::F64, true),
            (Constant::Int(42), Intrinsic::Any, true),
            (Constant::Int(42), Intrinsic::NoReturn, false),
        ] {
            let (vm, task, result) = apply(Opcode::TypeCheck, constant, target.type_index());
            assert!(matches!(result, DispatchResult::Continue));
            assert_eq!(
                vm.task_ref(task).unwrap().registers.get(Reg(1)).as_bool(),
                Some(expected)
            );
        }
    }

    #[test]
    fn closure_type_checks_use_function_metadata_and_validate_capture_layout() {
        let mut vm = crate::tests::make_vm();
        let signature = vm.type_pool_write().intern_structural(TypeKind::Function {
            params: vec![Intrinsic::I64.type_index()],
            ret: Intrinsic::I64.type_index(),
        });
        let wrong = vm.type_pool_write().intern_structural(TypeKind::Function {
            params: vec![Intrinsic::Bool.type_index()],
            ret: Intrinsic::I64.type_index(),
        });
        vm.add_function(runtime::FunctionCode {
            display_owner: None,
            abi: nsbc::FunctionAbi::value_only(1),
            func_id: nsbc::FuncId(0),
            instructions: vec![],
            register_count: 32,
            param_count: 1,
            is_closure: false,
            function_type: signature,
        });
        let task = vm.spawn_root(nsbc::FuncId(0));
        // SAFETY: TestVm owns an operation; initialize and publish this exact
        // two-word closure before any further managed allocation or safepoint.
        let payload = unsafe {
            vm.heap_mut()
                .alloc_object(Intrinsic::Closure.type_index(), 2)
        }
        .unwrap();
        unsafe {
            runtime::ClosureEnv::write(payload.as_ptr(), nsbc::FuncId(0), &[]);
        }
        let value = unsafe { TaggedValue::from_heap_ptr(payload.as_ptr()) };
        vm.task_mut(task).unwrap().registers.set(Reg(0), value);
        assert!(vm.value_matches_type(value, signature, 0).unwrap());
        assert!(!vm.value_matches_type(value, wrong, 0).unwrap());
        assert_eq!(vm.reflected_type(value).unwrap(), signature);
        // SAFETY: exclusively borrowed fixture VM owns the live payload. A
        // count of one cannot fit this object's two metadata-only words.
        unsafe {
            payload.as_ptr().cast::<u64>().add(1).write(1);
        }
        assert!(matches!(vm.reflected_type(value), Err(VmError::TypeError)));
    }

    #[test]
    fn type_descriptors_validate_pool_bounds_and_format_names() {
        let mut vm = crate::tests::make_vm();
        assert!(matches!(
            vm.push_constant(&Constant::Type(TypeIndex::from_raw(4095))),
            Err(VmError::InvalidType(_))
        ));
        assert!(matches!(
            vm.type_value(TypeIndex::INVALID),
            Err(VmError::InvalidType(_))
        ));
        let value = vm.type_value(Intrinsic::I64.type_index()).unwrap();
        assert_eq!(
            vm.reflected_type(value).unwrap(),
            Intrinsic::Type.type_index()
        );
        let task = vm.spawn_root(nsbc::FuncId(0));
        let ctx = crate::BuiltinCtx::new(&mut vm, task, 0);
        assert_eq!(ctx.format_value(value).unwrap(), "i64");
        let null_ty = ctx.vm.type_pool_read().null_type();
        let value = ctx.vm.type_value(null_ty).unwrap();
        assert_eq!(ctx.format_value(value).unwrap(), "?NoReturn");
        drop(ctx);
        *vm.type_pool_write() = type_pool::TypePool::new();
        assert!(matches!(
            vm.reflected_type(TaggedValue::NULL),
            Err(VmError::InvalidType(_))
        ));
    }

    #[test]
    fn implicit_assertions_allow_widening_but_never_truncate() {
        let (_, _, result) = apply(
            Opcode::TypeAssert,
            Constant::Float(1.5),
            Intrinsic::I64.type_index(),
        );
        assert!(matches!(result, DispatchResult::Error(VmError::TypeError)));
        let (vm, task, result) = apply(
            Opcode::TypeAssert,
            Constant::Int(2),
            Intrinsic::F64.type_index(),
        );
        assert!(matches!(result, DispatchResult::Continue));
        let value = vm.task_ref(task).unwrap().registers.get(Reg(1));
        // SAFETY: the fixture VM owns the live value and no allocation occurs.
        assert_eq!(
            unsafe { Number::from_tagged(value) }.unwrap(),
            Number::F64(2.0)
        );
    }

    #[test]
    fn safe_casts_return_null_on_value_failure_but_reject_bad_metadata() {
        for constant in [Constant::Int(300), Constant::Str("a".into())] {
            let (vm, task, result) =
                apply(Opcode::TypeCastSafe, constant, Intrinsic::I8.type_index());
            assert!(matches!(result, DispatchResult::Continue));
            assert!(vm.task_ref(task).unwrap().registers.get(Reg(1)).is_null());
        }
        let (_, _, result) = apply(
            Opcode::TypeCastSafe,
            Constant::Int(42),
            TypeIndex::from_raw(4095),
        );
        assert!(matches!(
            result,
            DispatchResult::Error(VmError::InvalidType(_))
        ));
    }

    #[test]
    fn narrow_numeric_casts_preserve_target_identity() {
        let (vm, task, result) = apply(
            Opcode::TypeCast,
            Constant::Int(42),
            Intrinsic::I8.type_index(),
        );
        assert!(matches!(result, DispatchResult::Continue));
        let value = vm.task_ref(task).unwrap().registers.get(Reg(1));
        assert!(value.is_immediate());
        assert_eq!(
            vm.value_type(value).unwrap(),
            Some(Intrinsic::I8.type_index())
        );
        assert!(
            vm.value_matches_type(value, Intrinsic::I8.type_index(), 0)
                .unwrap()
        );
        assert!(
            !vm.value_matches_type(value, Intrinsic::U8.type_index(), 0)
                .unwrap()
        );
        // SAFETY: TestVm owns an operation, with value rooted in the register.
        assert_eq!(unsafe { Number::from_tagged(value) }, Some(Number::I64(42)));
    }

    #[test]
    fn optional_types_and_aliases_test_null_and_inner_values() {
        let vm = crate::tests::make_vm();
        let optional = vm.type_pool_write().register(type_pool::TypeInfo {
            kind: TypeKind::Optional {
                inner: Intrinsic::Bool.type_index(),
            },
            type_id: type_pool::TypeId::ZERO,
            size: 8,
            align: 8,
        });
        let alias = vm.type_pool_write().register(type_pool::TypeInfo {
            kind: TypeKind::Typealias {
                name: str_interner::intern("MaybeBool"),
                target: optional,
            },
            type_id: type_pool::TypeId::ZERO,
            size: 8,
            align: 8,
        });
        for target in [optional, alias] {
            assert!(vm.value_matches_type(TaggedValue::NULL, target, 0).unwrap());
            assert!(vm.value_matches_type(TaggedValue::TRUE, target, 0).unwrap());
            assert!(
                !vm.value_matches_type(TaggedValue::from_i64(1), target, 0)
                    .unwrap()
            );
        }
        assert!(
            !vm.value_matches_type(TaggedValue::NULL, Intrinsic::Unit.type_index(), 0)
                .unwrap()
        );
    }

    #[test]
    fn malformed_alias_cycles_produce_an_error_without_recursing() {
        let vm = crate::tests::make_vm();
        let index = TypeIndex::from_raw(vm.type_pool_read().len() as u32);
        let alias = vm.type_pool_write().register(type_pool::TypeInfo {
            kind: TypeKind::Typealias {
                name: str_interner::intern("Cycle"),
                target: index,
            },
            type_id: type_pool::TypeId::ZERO,
            size: 8,
            align: 8,
        });
        assert_eq!(alias, index);
        assert!(matches!(
            vm.canonical_type(alias),
            Err(VmError::InvalidType(_))
        ));
    }

    #[test]
    fn unresolved_associated_types_are_not_runtime_values_even_under_optional() {
        let mut vm = crate::tests::make_vm();
        let owner = vm.type_pool_read().well_known.display;
        let symbolic = vm.type_pool_write().register(type_pool::TypeInfo {
            kind: TypeKind::AssociatedType {
                trait_owner: owner,
                name: str_interner::intern("Item"),
            },
            type_id: type_pool::TypeId::ZERO,
            size: 0,
            align: 0,
        });
        let optional = vm
            .type_pool_write()
            .intern_structural(TypeKind::Optional { inner: symbolic });
        let function = vm.type_pool_write().intern_structural(TypeKind::Function {
            params: vec![],
            ret: optional,
        });
        for target in [symbolic, optional, function] {
            assert!(matches!(
                vm.type_value(target),
                Err(VmError::InvalidType(_))
            ));
            assert!(matches!(
                vm.value_matches_type(TaggedValue::NULL, target, 0),
                Err(VmError::InvalidType(_))
            ));
            assert!(matches!(
                vm.cast_value(TaggedValue::NULL, target, 0),
                Err(VmError::InvalidType(_))
            ));
            // Host-created descriptors also undergo the same runtime check.
            assert!(matches!(
                vm.reflected_type(TaggedValue::from_type(target).unwrap()),
                Err(VmError::InvalidType(_))
            ));
        }
        let concrete = vm.type_pool_write().intern_structural(TypeKind::Optional {
            inner: Intrinsic::Str.type_index(),
        });
        assert!(
            vm.value_matches_type(TaggedValue::NULL, concrete, 0)
                .unwrap()
        );
    }

    #[test]
    fn trait_queries_need_lexical_authority_and_never_borrow_a_previous_query() {
        let mut vm = crate::tests::make_vm();
        let mut pool = type_pool::TypePool::with_intrinsics();
        pool.install_scopes(vec![
            type_pool::ScopeContext {
                parent: None,
                package: 0,
                assoc_type: None,
            },
            type_pool::ScopeContext {
                parent: Some(0),
                package: 0,
                assoc_type: None,
            },
        ])
        .unwrap();
        let marker = pool.well_known.eq;
        pool.add_trait_impl(type_pool::TraitImplRecord {
            implementor: Intrinsic::I64.type_index(),
            trait_type: marker,
            visible_scope: Some(1),
            methods: vec![],
        });
        vm.install_type_pool(pool);
        let value = TaggedValue::from_i64(42);
        assert!(matches!(
            vm.value_matches_type(value, marker, 0),
            Err(VmError::MissingTraitContext)
        ));
        vm.worker.type_query_scope = Some(1);
        assert!(vm.value_matches_type(value, marker, 0).unwrap());
        vm.worker.type_query_scope = Some(0);
        assert!(!vm.value_matches_type(value, marker, 0).unwrap());
        vm.worker.type_query_scope = None;
        assert!(matches!(
            vm.value_matches_type(value, marker, 0),
            Err(VmError::MissingTraitContext)
        ));
        vm.install_type_pool(type_pool::TypePool::with_intrinsics());
        assert!(vm.worker.type_query_scope.is_none());
    }

    #[test]
    fn scan_kind_marks_strictly_leaf_aggregates_and_never_64bit_numerics() {
        let mut vm = crate::tests::make_vm();
        let opt_i32 = vm.type_pool_write().intern_structural(TypeKind::Optional {
            inner: Intrinsic::I32.type_index(),
        });
        let nullary_enum = vm.type_pool_write().register(type_pool::TypeInfo {
            kind: TypeKind::Enum {
                name: str_interner::intern("Color"),
                variants: vec![
                    type_pool::VariantInfo {
                        name: str_interner::intern("red"),
                        tag: 0,
                        fields: vec![],
                    },
                    type_pool::VariantInfo {
                        name: str_interner::intern("blue"),
                        tag: 1,
                        fields: vec![],
                    },
                ],
            },
            type_id: type_pool::TypeId(700, 1),
            size: 8,
            align: 8,
        });
        let leaf_struct = vm.type_pool_write().register(type_pool::TypeInfo {
            kind: TypeKind::Struct {
                name: str_interner::intern("Leaf"),
                fields: vec![
                    type_pool::FieldInfo {
                        name: str_interner::intern("a"),
                        ty: Intrinsic::Bool.type_index(),
                        offset: 0,
                        has_default: false,
                    },
                    type_pool::FieldInfo {
                        name: str_interner::intern("b"),
                        ty: Intrinsic::I32.type_index(),
                        offset: 8,
                        has_default: false,
                    },
                    type_pool::FieldInfo {
                        name: str_interner::intern("c"),
                        ty: opt_i32,
                        offset: 16,
                        has_default: false,
                    },
                    type_pool::FieldInfo {
                        name: str_interner::intern("d"),
                        ty: nullary_enum,
                        offset: 24,
                        has_default: false,
                    },
                ],
            },
            type_id: type_pool::TypeId(700, 2),
            size: 32,
            align: 8,
        });
        assert_eq!(vm.cached_type_scan_kind(leaf_struct), ScanKind::Leaf);

        // 64-bit/128-bit numeric fields can box onto the heap and MUST NEVER be marked Leaf!
        for intr in [
            Intrinsic::I64,
            Intrinsic::U64,
            Intrinsic::Isize,
            Intrinsic::Usize,
            Intrinsic::F64,
            Intrinsic::I128,
            Intrinsic::U128,
            Intrinsic::Str,
            Intrinsic::Any,
        ] {
            let tuple_ty = vm.type_pool_write().intern_structural(TypeKind::Tuple {
                elements: vec![Intrinsic::Bool.type_index(), intr.type_index()],
            });
            assert_eq!(
                vm.cached_type_scan_kind(tuple_ty),
                ScanKind::AllTagged,
                "intrinsic {intr:?} must not be marked ScanKind::Leaf"
            );
        }

        // Verify runtime header ScanKind stamping on List, Map, Bytes, Future, and MapBuffer.
        let list = vm.new_list(4).unwrap();
        let list_hdr = unsafe { ObjectHeader::from_payload_ptr(list.as_heap_ptr().unwrap()) };
        assert_eq!(list_hdr.scan_kind(), ScanKind::Slot2Only);

        let map = vm.new_map(4).unwrap();
        let map_hdr = unsafe { ObjectHeader::from_payload_ptr(map.as_heap_ptr().unwrap()) };
        assert_eq!(map_hdr.scan_kind(), ScanKind::Slot2Only);
        let map_layout = vm.map_layout_unlocked(map).unwrap();
        let map_buf_hdr = unsafe { ObjectHeader::from_payload_ptr(map_layout.buffer.cast::<u8>()) };
        assert_eq!(map_buf_hdr.scan_kind(), ScanKind::MapBuffer);

        let bytes = vm.new_bytes_with_len(8, 0).unwrap();
        let bytes_hdr = unsafe { ObjectHeader::from_payload_ptr(bytes.as_heap_ptr().unwrap()) };
        assert_eq!(bytes_hdr.scan_kind(), ScanKind::Slot3Only);

        let fut = vm
            .alloc_future_wrapper(Intrinsic::I64.type_index(), 1)
            .unwrap();
        let fut_hdr = unsafe { ObjectHeader::from_payload_ptr(fut.as_heap_ptr().unwrap()) };
        assert_eq!(fut_hdr.scan_kind(), ScanKind::Leaf);
    }
}
