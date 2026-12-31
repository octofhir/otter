//! x86-64 Graph guards over current object, indexed and callable layouts.
//!
//! # Contents
//! - Primitive String, shape, body, bounds, hole and detach-protector checks.
//! - Native/function identity, intrinsic-prototype method and
//!   Function.prototype.call proofs.
//! - Shared ordinary-receiver and exact body-word checks.
//!
//! # Invariants
//! - Every failed speculative proof leaves through the node's eager recipe.
//! - Cell and null checks precede body reads; no guard has heap effects.
//! - Inputs survive checks; only r10/r11 and declared temporaries are clobbered.
//! - Exact eligible shape identity fixes lookup state. Dynamic shared probes
//!   read the sole current ShapeState byte and permit provisional feedback.
//!
//! # See also
//! - `otter_vm::jit` owns layouts and typed guard declarations.
//! - `otter_vm::object::ShapeState` owns immutable lookup/allocation facts.
//! - [`super::properties`] resolves fields after these shape proofs.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm};
use otter_vm::{
    jit::{JitBodyGuard, JitGuardWidth},
    native_abi as abi,
    value::tag,
};

use super::Codegen;
use crate::x86_64::values::emit_load_symbol_u64;
use crate::{
    Unsupported,
    artifact::relocation::RelocationTarget,
    graph::{
        call::IntrinsicMethod,
        ir::{DeoptReason, Kind, NodeId},
    },
};

impl Codegen<'_> {
    fn add_loop_index_offset(&mut self, offset: i64) {
        if offset == 0 {
            return;
        }
        if let Ok(immediate) = i32::try_from(offset) {
            dynasm!(self.ops ; .arch x64 ; add r10, immediate);
        } else {
            self.load_immediate(11, offset as u64);
            dynasm!(self.ops ; .arch x64 ; add r10, r11);
        }
    }

    pub(super) fn emit_guard(&mut self, node: NodeId) -> Result<bool, Unsupported> {
        let assigned = self.allocation.node(node);
        let input = |index| Self::gp(assigned.inputs[index]);
        match self.graph.node(node).kind.clone() {
            Kind::CheckNumber => {
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                self.load_immediate(10, tag::NUMBER_TAG);
                dynasm!(self.ops ; .arch x64 ; test Rq(input(0)), r10 ; jz =>exit);
            }
            Kind::CheckString => {
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                let type_tag = self.view_of(node).string_layout.string_type_tag;
                self.emit_cell_guard(input(0), exit);
                dynasm!(self.ops ; .arch x64
                    ; cmp BYTE [Rq(input(0))], type_tag as i8
                    ; jne =>exit);
            }
            // A writable site's shapes come from store handlers, which no
            // prototype shape receives; a shape's state never changes, and
            // this code keeps its shapes alive, so an exact match proves the
            // receiver's role too.
            Kind::CheckShapes {
                shapes,
                cell_proved,
                ..
            } => {
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                if !cell_proved {
                    self.emit_cell_guard(input(0), exit);
                }
                let matched = self.ops.new_dynamic_label();
                self.emit_body_load(
                    input(0),
                    10,
                    otter_vm::jit::JIT_MAP_WORD_BYTE,
                    JitGuardWidth::Word32,
                );
                for shape in shapes {
                    dynasm!(self.ops ; .arch x64 ; cmp r10d, shape as i32 ; je =>matched);
                }
                dynasm!(self.ops ; .arch x64 ; jmp =>exit ; =>matched);
            }
            Kind::CheckBounds => {
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                dynasm!(self.ops ; .arch x64 ; movsxd r10, Rd(input(0)) ; cmp r10, Rq(input(1)) ; jae =>exit);
            }
            Kind::CheckLoopTripCount { inclusive } => {
                let trips = Self::gp(assigned.result.expect("a loop trip count"));
                if inclusive {
                    let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                    dynasm!(self.ops ; .arch x64 ; cmp Rd(input(1)), i32::MAX ; je =>exit);
                }
                dynasm!(self.ops ; .arch x64
                    ; movsxd r10, Rd(input(0)) ; movsxd r11, Rd(input(1))
                    ; sub r11, r10);
                if inclusive {
                    dynasm!(self.ops ; .arch x64 ; inc r11);
                }
                dynasm!(self.ops ; .arch x64 ; mov Rq(trips), r11);
            }
            Kind::CheckLoopIndexRange {
                min_offset,
                max_offset,
            } => {
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                let done = self.ops.new_dynamic_label();
                dynasm!(self.ops ; .arch x64
                    ; test Rq(input(1)), Rq(input(1)) ; jle =>done
                    ; movsxd r10, Rd(input(0)));
                self.add_loop_index_offset(min_offset);
                dynasm!(self.ops ; .arch x64
                    ; test r10, r10 ; js =>exit
                    ; movsxd r10, Rd(input(0))
                    ; add r10, Rq(input(1)) ; cmp r10, i32::MAX ; jg =>exit);
                self.add_loop_index_offset(max_offset - 1);
                if max_offset > 1 {
                    dynasm!(self.ops ; .arch x64 ; cmp r10, i32::MAX ; jg =>exit);
                }
                dynasm!(self.ops ; .arch x64 ; cmp r10, Rq(input(2)) ; jae =>exit ; =>done);
            }
            Kind::CheckArrayIteration(realm) => {
                let iteration = self
                    .view_of(node)
                    .array_iteration
                    .ok_or(Unsupported::OperandShape("array iteration proof"))?;
                let miss = self.eager_exit(node, DeoptReason::WrongValue);
                let receiver = input(0);
                self.emit_cell_guard(receiver, miss);
                dynasm!(self.ops ; .arch x64 ; cmp BYTE [Rq(receiver)], iteration.array_type_tag as i8 ; jne =>miss);
                self.emit_body_guard(receiver, iteration.receiver_guard, miss);
                dynasm!(self.ops ; .arch x64
                    ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
                    ; mov r10, [r10 + crate::entry::VM_THREAD_ACTIVE_REALM_CELL_OFFSET as i32]
                    ; test r10, r10 ; jz =>miss ; cmp DWORD [r10], realm as i32 ; jne =>miss);
                for validity in [iteration.iterable, iteration.iterator] {
                    self.emit_validity_guard(validity, miss);
                }
            }
            Kind::CheckArrayBufferProtector | Kind::CheckArrayIndexProtector => {
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                let offset = if self.graph.node(node).kind == Kind::CheckArrayIndexProtector {
                    crate::entry::VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET
                } else {
                    crate::entry::VM_THREAD_ARRAY_BUFFER_DETACH_PROTECTOR_CELL_OFFSET
                };
                dynasm!(self.ops ; .arch x64
                    ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
                    ; mov r10, [r10 + offset as i32]
                    ; test r10, r10 ; jz =>exit
                    ; cmp BYTE [r10], 0 ; jne =>exit);
            }
            Kind::CheckElements {
                receiver: layout,
                guards,
                holes,
                cached_base,
            } => {
                let receiver = input(0);
                let exit = self.eager_exit(node, DeoptReason::WrongShape);
                self.emit_cell_guard(receiver, exit);
                let shape = layout.guard();
                match shape.width {
                    JitGuardWidth::Byte => dynasm!(self.ops ; .arch x64
                        ; cmp BYTE [Rq(receiver) + shape.byte as i32], shape.expect as i8 ; jne =>exit),
                    JitGuardWidth::Word32 => dynasm!(self.ops ; .arch x64
                        ; cmp DWORD [Rq(receiver) + shape.byte as i32], shape.expect as i32 ; jne =>exit),
                    JitGuardWidth::Word64 => unreachable!("immutable receiver layout word"),
                }
                for guard in guards.into_iter().flatten() {
                    self.emit_body_guard(receiver, guard, exit);
                }
                if let Some(byte) = cached_base {
                    let destination = Self::gp(self.loc(node).result.expect("checked typed base"));
                    self.emit_body_load(receiver, 10, byte, JitGuardWidth::Word64);
                    dynasm!(self.ops ; .arch x64
                        ; test r10, r10 ; jz =>exit
                        ; mov Rq(destination), r10);
                }
                if let Some(holes) = holes {
                    let matched = self.ops.new_dynamic_label();
                    self.emit_body_load(receiver, 10, holes.kind_byte, JitGuardWidth::Byte);
                    dynasm!(self.ops ; .arch x64
                        ; cmp r10d, holes.packed_kind as i32 ; je =>matched
                        ; cmp r10d, holes.holey_kind as i32 ; jne =>exit ; =>matched);
                }
            }
            Kind::ProbeTypedView(view) => {
                let receiver = input(0);
                let destination = Self::gp(assigned.result.expect("typed view count"));
                let no = self.ops.new_dynamic_label();
                let done = self.ops.new_dynamic_label();
                let map_byte = otter_vm::jit::JitElementReceiver::Map(view.map)
                    .guard()
                    .byte as i32;
                self.emit_cell_guard(receiver, no);
                dynasm!(self.ops ; .arch x64
                    ; cmp DWORD [Rq(receiver) + map_byte], view.map as i32 ; jne =>no
                    ; cmp QWORD [Rq(receiver) + view.cached_base as i32], 0 ; je =>no
                    ; mov Rq(destination), [Rq(receiver) + view.length as i32] ; jmp =>done
                    ; =>no);
                self.load_immediate(destination, u64::MAX);
                dynasm!(self.ops ; .arch x64 ; =>done);
            }
            Kind::CheckElementPresent => {
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                self.load_immediate(11, tag::VALUE_HOLE);
                dynasm!(self.ops ; .arch x64 ; mov r10d, Rd(input(1)) ; cmp [Rq(input(0)) + r10 * 8], r11 ; je =>exit);
            }
            Kind::LoadPresentElement { exact_int32 } => {
                let exit = self.eager_exit(
                    node,
                    if exact_int32 {
                        DeoptReason::WrongType
                    } else {
                        DeoptReason::OutOfBounds
                    },
                );
                let destination = Self::gp(self.loc(node).result.expect("a result"));
                // The result lands only after the check: the exit may still
                // read either input's register.
                dynasm!(self.ops ; .arch x64
                    ; mov r10d, Rd(input(1)) ; mov r10, [Rq(input(0)) + r10 * 8]);
                if exact_int32 {
                    dynasm!(self.ops ; .arch x64 ; mov r11, r10 ; sar r11, 49
                        ; cmp r11, -1 ; jne =>exit ; mov Rd(destination), r10d);
                } else {
                    self.load_immediate(11, tag::VALUE_HOLE);
                    dynasm!(self.ops ; .arch x64 ; cmp r10, r11 ; je =>exit
                        ; mov Rq(destination), r10);
                }
            }
            Kind::CheckHoleyElementPresent(holes) => {
                let exit = self.eager_exit(node, DeoptReason::OutOfBounds);
                self.emit_hole_bit(holes, input(0), input(1));
                dynasm!(self.ops ; .arch x64 ; jc =>exit);
            }
            Kind::CheckNative(identity, reason) => {
                let exit = self.eager_exit(node, reason);
                self.emit_native_identity(input(0), identity, exit);
            }
            Kind::CountInlineCall => {
                let done = self.ops.new_dynamic_label();
                let source = &self.view_of(node).code_block;
                let address = source.source_work().native_address() as u64;
                let target = RelocationTarget::SourceWorkCell {
                    function_id: source.id,
                };
                emit_load_symbol_u64(&mut self.ops, &mut self.relocations, 10, address, target);
                dynasm!(self.ops
                    ; .arch x64
                    ; mov r11, [r10 + abi::INLINE_CALL_BUDGET_OFFSET as i32]
                    ; sub r11, 1
                    ; js =>done
                    ; mov [r10 + abi::INLINE_CALL_BUDGET_OFFSET as i32], r11
                    ; jne =>done
                    ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
                    ; mov r10, [r10 + std::mem::offset_of!(abi::VmThread, inline_calls_ready) as i32]
                    ; test r10, r10
                    ; jz =>done
                    ; mov BYTE [r10], 1
                    ; =>done
                );
            }
            Kind::CheckArgumentsElided => {
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                dynasm!(self.ops ; .arch x64 ; cmp DWORD [r14 + abi::NATIVE_FRAME_ARGUMENTS_OBJECT_OFFSET as i32], 0 ; jne =>exit);
            }
            Kind::CheckStackHeadroom => {
                let exit = self.eager_exit(node, DeoptReason::Unsupported);
                dynasm!(self.ops
                    ; .arch x64
                    ; mov r10, rsp
                    ; sub r10, crate::graph::ir::TAIL_CALL_STACK_RESERVE as i32
                    ; cmp r10, [r15 + crate::entry::NATIVE_STACK_LIMIT_OFFSET as i32]
                    ; jb =>exit
                );
            }
            Kind::CheckFunction { function_id, cell } => {
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                self.emit_function_identity(
                    function_id,
                    cell,
                    self.graph.node(node).pc,
                    input(0),
                    exit,
                );
            }
            Kind::LoadClassConstructor => {
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                let destination = Self::gp(self.loc(node).result.expect("a result"));
                let class = self.view_of(node).class_constructor_layout;
                self.emit_cell_guard(input(0), exit);
                dynasm!(self.ops ; .arch x64
                    ; cmp BYTE [Rq(input(0))], class.type_tag as i8 ; jne =>exit
                    ; mov Rq(destination), [Rq(input(0)) + class.ctor_byte as i32]);
            }
            Kind::CheckFloat64Bits(bits) => {
                let value = Self::fp(self.loc(node).inputs[0]);
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                self.load_immediate(11, bits);
                dynasm!(self.ops ; .arch x64 ; movq r10, Rx(value) ; cmp r10, r11 ; jne =>exit);
            }
            Kind::CheckTaggedBits(bits) => {
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                self.load_immediate(11, bits);
                dynasm!(self.ops ; .arch x64 ; cmp Rq(input(0)), r11 ; jne =>exit);
            }
            Kind::CheckBoolean => {
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                dynasm!(self.ops ; .arch x64
                    ; mov r10, Rq(input(0)) ; and r10, -2 ; cmp r10, tag::VALUE_FALSE as i32 ; jne =>exit);
            }
            Kind::CheckKeyAtom(atom) => {
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                let (type_tag, atom_byte, expected) = atom.guard(self.view);
                let value = input(0);
                self.emit_cell_guard(value, exit);
                dynasm!(self.ops ; .arch x64
                    ; cmp BYTE [Rq(value)], type_tag as i8 ; jne =>exit
                    ; cmp DWORD [Rq(value) + atom_byte as i32], expected as i32 ; jne =>exit
                );
            }
            Kind::CheckCellValue(cell) => {
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                let target = RelocationTarget::CalleeIdentityCell {
                    function_id: self.view_of(node).code_block.id,
                    call_pc: self.graph.node(node).pc,
                };
                emit_load_symbol_u64(&mut self.ops, &mut self.relocations, 11, cell, target);
                dynasm!(self.ops ; .arch x64 ; cmp Rq(input(0)), [r11] ; jne =>exit);
            }
            Kind::LoadCellValue(cell) => {
                let destination = Self::gp(self.loc(node).result.expect("a result"));
                let source = self.view_of(node);
                let target = if source.unique_closure_context == Some(cell) {
                    RelocationTarget::ClosureContextCell {
                        function_id: source.code_block.id,
                    }
                } else {
                    RelocationTarget::CalleeIdentityCell {
                        function_id: source.code_block.id,
                        call_pc: self.graph.node(node).pc,
                    }
                };
                emit_load_symbol_u64(&mut self.ops, &mut self.relocations, 11, cell, target);
                dynasm!(self.ops ; .arch x64 ; mov Rq(destination), [r11]);
            }
            Kind::CheckNotHole => {
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                self.load_immediate(10, tag::VALUE_HOLE);
                dynasm!(self.ops ; .arch x64 ; cmp Rq(input(0)), r10 ; je =>exit);
            }
            Kind::CheckFunctionPrototypeCall(byte_pc) => {
                self.emit_check_function_prototype_call(
                    node,
                    byte_pc,
                    input(0),
                    assigned.gp_temps[0],
                )?;
            }
            Kind::CheckGuardedMethod(byte_pc) => {
                let (method, site) =
                    crate::graph::call::guarded_intrinsic_method(self.view_of(node), byte_pc)?;
                let exit = self.eager_exit(node, DeoptReason::WrongValue);
                self.emit_intrinsic_method_identity(
                    method,
                    site,
                    input(0),
                    assigned.gp_temps[0],
                    exit,
                );
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn emit_cell_guard(&mut self, value: u8, miss: DynamicLabel) {
        self.load_immediate(10, tag::NOT_CELL_MASK);
        dynasm!(self.ops ; .arch x64 ; test Rq(value), r10 ; jnz =>miss ; test Rq(value), Rq(value) ; jz =>miss);
    }

    /// Published ordinary cell. Static users must prove an exact eligible
    /// baked shape before reading a field; this prefix claims no state facts.
    pub(super) fn emit_object_receiver(&mut self, receiver: u8, miss: DynamicLabel) {
        self.emit_cell_guard(receiver, miss);
        dynasm!(self.ops ; .arch x64
            ; cmp BYTE [Rq(receiver)], crate::entry::OBJECT_BODY_TYPE_TAG as i8 ; jne =>miss);
    }

    /// Current immutable ShapeState in r10d; only r10/r11 and flags change.
    /// A published object has a non-null shape and remains unchanged.
    pub(super) fn emit_shape_state(&mut self, receiver: u8) {
        let view = self.view;
        self.load_immediate(11, 0xffff_ffff_0000_0000);
        dynasm!(self.ops ; .arch x64
            ; and r11, Rq(receiver)
            ; mov r10d, [Rq(receiver) + view.object_shape_byte as i32]
            ; add r10, r11
            ; movzx r10d, BYTE [r10 + view.shape_state_byte as i32]);
    }

    pub(super) fn emit_body_guard(
        &mut self,
        receiver: u8,
        guard: JitBodyGuard,
        miss: DynamicLabel,
    ) {
        self.emit_body_load(receiver, 10, guard.byte, guard.width);
        if guard.tested_bit().is_some() {
            debug_assert_eq!(guard.expect, 0);
            dynasm!(self.ops ; .arch x64 ; test r10d, guard.mask as i32 ; jne =>miss);
        } else if guard.expect == 0 {
            dynasm!(self.ops ; .arch x64 ; test r10, r10 ; jne =>miss);
        } else {
            self.load_immediate(11, u64::from(guard.expect));
            dynasm!(self.ops ; .arch x64 ; cmp r10, r11 ; jne =>miss);
        }
    }

    pub(super) fn emit_native_identity(&mut self, value: u8, identity: u32, miss: DynamicLabel) {
        self.emit_cell_guard(value, miss);
        dynasm!(self.ops ; .arch x64
            ; cmp BYTE [Rq(value)], self.view.collection_layout.native_function_type_tag as i8 ; jne =>miss
            ; cmp DWORD [Rq(value) + self.view.native_call_layout.identity_byte as i32], identity as i32 ; jne =>miss);
    }

    pub(super) fn emit_function_identity(
        &mut self,
        function_id: u32,
        cell: u64,
        pc: u32,
        value: u8,
        miss: DynamicLabel,
    ) {
        let proved = self.ops.new_dynamic_label();
        let verified = self.ops.new_dynamic_label();
        let prove = self.ops.new_dynamic_label();
        let target = RelocationTarget::CalleeIdentityCell {
            function_id,
            call_pc: pc,
        };
        if cell != 0 {
            emit_load_symbol_u64(
                &mut self.ops,
                &mut self.relocations,
                11,
                cell,
                target.clone(),
            );
            dynasm!(self.ops ; .arch x64 ; cmp Rq(value), [r11] ; je =>proved);
        }
        self.load_immediate(10, tag::box_function_id(function_id));
        dynasm!(self.ops ; .arch x64 ; cmp Rq(value), r10 ; jne =>prove ; =>verified);
        if cell != 0 {
            emit_load_symbol_u64(&mut self.ops, &mut self.relocations, 11, cell, target);
            dynasm!(self.ops ; .arch x64 ; mov [r11], Rq(value));
        }
        dynasm!(self.ops ; .arch x64 ; =>proved);
        // The closure proof leaves the hot path.
        let layout = self.view.closure_call_layout;
        self.deferred.push(Box::new(move |codegen: &mut Codegen<'_>| {
            dynasm!(codegen.ops ; .arch x64 ; =>prove);
            codegen.emit_cell_guard(value, miss);
            dynasm!(codegen.ops ; .arch x64
                ; cmp BYTE [Rq(value)], otter_vm::closure::JS_CLOSURE_BODY_TYPE_TAG as i8 ; jne =>miss
                ; test DWORD [Rq(value) + layout.flags_byte as i32], layout.runtime_setup_flags as i32 ; jnz =>miss
                ; cmp DWORD [Rq(value) + layout.function_id_byte as i32], function_id as i32 ; jne =>miss
                ; jmp =>verified);
        }));
    }

    fn emit_check_function_prototype_call(
        &mut self,
        node: NodeId,
        byte_pc: u32,
        value: u8,
        holder: u8,
    ) -> Result<(), Unsupported> {
        let proof = self
            .view_of(node)
            .function_prototype_calls
            .get(&byte_pc)
            .ok_or(Unsupported::OperandShape("x86 graph f.call site"))?
            .proof;
        let miss = self.eager_exit(node, DeoptReason::WrongValue);
        if let Some(lookup) = proof.lookup {
            self.emit_intrinsic_method_identity(
                IntrinsicMethod {
                    receiver: lookup.receiver,
                    holder: crate::graph::call::IntrinsicHolder::Shape(lookup.holder_shape),
                    field: lookup.call_field,
                    native_ref: proof.call_native_ref,
                },
                (byte_pc, abi::STUB_JIT_RESOLVE_METHOD.id),
                value,
                holder,
                miss,
            );
        } else {
            self.emit_native_identity(value, proof.call_native_ref, miss);
        }
        Ok(())
    }

    /// Branch to `miss` unless `value` is `method`'s receiver and reads its
    /// builtin from the pinned prototype, whose reference the site
    /// `(byte_pc, stub id)` names. Clobbers `holder`, `r10` and `r11`.
    pub(super) fn emit_intrinsic_method_identity(
        &mut self,
        method: IntrinsicMethod,
        (byte_pc, stub_id): (u32, u32),
        value: u8,
        holder: u8,
        miss: DynamicLabel,
    ) {
        self.emit_intrinsic_prototype(method.receiver, byte_pc, value, holder, miss, stub_id);
        let view = self.view;
        match method.holder {
            crate::graph::call::IntrinsicHolder::Shape(shape) => dynasm!(self.ops ; .arch x64
                ; cmp DWORD [Rq(holder) + view.object_shape_byte as i32], shape as i32 ; jne =>miss),
            // A dictionary-mode holder keeps every existing key's slot while
            // its layout epoch is unchanged.
            crate::graph::call::IntrinsicHolder::Dictionary(layout) => {
                emit_load_symbol_u64(
                    &mut self.ops,
                    &mut self.relocations,
                    11,
                    view.cage_base as u64,
                    RelocationTarget::GcCageBase,
                );
                dynasm!(self.ops ; .arch x64
                    ; mov r10d, [Rq(holder) + view.object_shape_byte as i32]
                    ; test BYTE [r11 + r10 + view.shape_state_byte as i32], otter_vm::object::ShapeState::DICTIONARY_MASK as i8
                    ; jz =>miss
                    ; mov r10d, [Rq(holder) + view.object_exotic_handle_byte as i32]
                    ; test r10d, r10d
                    ; jz =>miss
                    ; add r10, r11
                    ; cmp DWORD [r10 + view.exotic_dictionary_layout_byte as i32], layout as u32 as i32
                    ; jne =>miss);
            }
        }
        crate::x86_64::fields::emit_own_field(
            &mut self.ops,
            view.field_layout,
            holder,
            holder,
            method.field,
            crate::field_access::FieldAccess::LoadTagged,
        );
        self.emit_native_identity(holder, method.native_ref, miss);
    }
}
