//! Checked field access against both the allocation and its declared layout.

use std::sync::atomic::{AtomicU64, Ordering};

use gc::ObjectHeader;
use runtime::TaggedValue;
use type_pool::{TypeIndex, TypeKind};

use crate::{Vm, VmError};

impl Vm {
    fn field_layout(
        &self,
        object: TaggedValue,
        index: u32,
    ) -> Result<(*const u8, TypeIndex), VmError> {
        let pointer = object.as_heap_ptr().ok_or(VmError::TypeError)?;
        // SAFETY: live heap-tagged operands are rooted for the VM operation.
        let header = unsafe { ObjectHeader::from_payload_ptr(pointer) };
        if !header.is_ordinary() {
            return Err(VmError::TypeError);
        }
        let field = {
            let tp = self.type_pool_read();
            let ty = tp
                .canonical_type(header.type_index)
                .ok_or(VmError::TypeError)?;
            if tp.is_reserved_collection_role(ty) {
                return Err(VmError::TypeError);
            }
            match &tp.get(ty).kind {
                TypeKind::Struct { fields, .. } if header.payload_words() == fields.len() => {
                    fields.get(index as usize).map(|field| field.ty)
                }
                TypeKind::Tuple { elements } if header.payload_words() == elements.len() => {
                    elements.get(index as usize).copied()
                }
                TypeKind::Newtype { inner, .. } if header.payload_words() == 1 => {
                    (index == 0).then_some(*inner)
                }
                _ => return Err(VmError::TypeError),
            }
            .ok_or(VmError::InvalidField(index))?
        };
        if index as usize >= header.payload_words() {
            return Err(VmError::InvalidField(index));
        }
        Ok((pointer, field))
    }

    pub(super) fn load_field_value(
        &mut self,
        object: TaggedValue,
        index: u32,
    ) -> Result<TaggedValue, VmError> {
        let (pointer, ty) = self.field_layout(object, index)?;
        // SAFETY: `field_layout` checked allocation bounds and 8-byte payload alignment;
        // atomic `Acquire` load prevents data-race UB on shared heap structs across workers.
        let value =
            unsafe { (&*pointer.cast::<AtomicU64>().add(index as usize)).load(Ordering::Acquire) };
        self.assert_value_type(TaggedValue::from_raw(value), ty)
    }

    pub(super) fn store_field_value(
        &mut self,
        object: TaggedValue,
        index: u32,
        value: TaggedValue,
    ) -> Result<(), VmError> {
        let (pointer, ty) = self.field_layout(object, index)?;
        // Fast path: bypass `with_temporary_roots` when `value` already satisfies `ty`
        // without allocating, so `object` cannot move before the store.
        if let Some(checked) = self.try_assert_value_type_no_alloc(value, ty) {
            let value = checked?;
            let slot_ptr = unsafe { pointer.cast_mut().cast::<u64>().add(index as usize) };
            // SAFETY: `field_layout` checked bounds/alignment and no allocation occurred;
            // atomic `Release` store publishes the 64-bit `TaggedValue` without tearing or UB.
            unsafe {
                (&*slot_ptr.cast::<AtomicU64>()).store(value.raw(), Ordering::Release);
                self.write_barrier_slot(pointer.cast_mut(), slot_ptr, value.raw());
            }
            return Ok(());
        }
        let root = self.worker_roots().temporary_values.borrow().len();
        self.with_temporary_roots(&[object, value], |vm| {
            let value = vm.worker_roots().temporary_values.borrow()[root + 1];
            let value = vm.assert_value_type(value, ty)?;
            let object = vm.worker_roots().temporary_values.borrow()[root];
            let (pointer, _) = vm.field_layout(object, index)?;
            let slot_ptr = unsafe { pointer.cast_mut().cast::<u64>().add(index as usize) };
            // SAFETY: receiver reloaded after conversion and exact field bounds rechecked;
            // atomic `Release` store publishes the 64-bit `TaggedValue` without tearing or UB.
            unsafe {
                (&*slot_ptr.cast::<AtomicU64>()).store(value.raw(), Ordering::Release);
                vm.write_barrier_slot(pointer.cast_mut(), slot_ptr, value.raw());
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use nsbc::{FuncId, Instruction, Reg};
    use runtime::FunctionCode;
    use type_pool::{Intrinsic, TypeId, TypeInfo};

    use super::*;
    use crate::{VmResult, tests::make_vm};

    #[test]
    fn field_stores_reject_wrong_types_and_reads_reject_uninitialized_values() {
        for store in [false, true] {
            let mut vm = make_vm();
            let ty = vm.type_pool_write().register(TypeInfo {
                kind: TypeKind::Tuple {
                    elements: vec![Intrinsic::I64.type_index()],
                },
                type_id: TypeId(99, 100),
                size: 8,
                align: 8,
            });
            let access = if store {
                Instruction::store_field(Reg(1), 0, Reg(0))
            } else {
                Instruction::load_field(Reg(0), Reg(1), 0)
            };
            vm.add_function(FunctionCode {
                display_owner: None,
                abi: nsbc::FunctionAbi::value_only(0),
                func_id: FuncId(0),
                instructions: [
                    Instruction::new_object(Reg(1), ty),
                    Instruction::load_true(Reg(0)),
                    access,
                ]
                .into_iter()
                .map(Instruction::encode)
                .collect(),
                register_count: 32,
                param_count: 0,
                is_closure: false,
                function_type: TypeIndex::INVALID,
            });
            vm.spawn_root(FuncId(0));
            assert!(matches!(vm.run(), VmResult::Error(VmError::TypeError)));
            assert_eq!(vm.active_stack_count(), 0);
        }
    }
}
