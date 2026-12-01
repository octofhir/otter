//! Primitive Number/String operations over canonical Graph operands.
//!
//! # Contents
//! - Native string LAB fits and Number addition on one source operation,
//!   placed by the `+` instruction's allocation site.
//! - A Number's decimal string read from the isolate's cache.
//! - Inline indexed string reads with a collecting rope path.
//! - BigInt binary operators through their allocating Probe.
//! - Typed UTF-16/numeric ordering through the VM's NoAlloc boundary.
//!
//! # Invariants
//! Add fits may keep operands in registers. Cold probes save their canonical
//! traced homes and restore GC-updated registers before every eager exit.
//! Neither content ordering nor native fits can collect or reenter.
//! No character pointer escapes the node. Unsupported values leave
//! before observable coercion at the exact source instruction.
//! A tracking site leaves before any effect once it tenures; one the
//! collector declined keeps tagging cells, which only its counters see.
//! An old site's cons takes the write barrier for both children itself, so
//! a young or white child never sends it to the collecting Probe.
//!
//! # See also
//! - `super::lexical` owns the sole collecting fixed-value Probe packet.
//! - `otter_vm::runtime_stubs` owns primitive conversion and comparison.

use super::super::Condition;
use super::*;
use crate::allocation::ConcatPlacement;
use crate::entry::VM_THREAD_GC_HEAP_OFFSET;
use otter_vm::jit::JIT_SITE_TENURE;

impl Codegen<'_> {
    fn primitive_inputs(&self, node: NodeId) -> Result<[AllocationValue; 2], crate::Unsupported> {
        self.primitive_operands::<2>(node)
    }

    fn primitive_operands<const N: usize>(
        &self,
        node: NodeId,
    ) -> Result<[AllocationValue; N], crate::Unsupported> {
        let assigned = self.allocation.node(node);
        let inputs = if N == 2
            && matches!(
                self.graph.node(node).kind,
                Kind::PrimitiveAdd { .. } | Kind::AppendArrayCharCodes
            ) {
            &assigned.inputs[..2]
        } else {
            assigned.inputs.as_slice()
        };
        let mut values = Vec::with_capacity(N);
        for &location in inputs {
            values.push(match location {
                Location::Gp(register) => AllocationValue::Register(register),
                Location::TaggedSlot(_) => {
                    AllocationValue::StackByte(self.slots.offset(location) + self.sp_delta)
                }
                Location::Constant(value) => match self.graph.node(value).kind {
                    Kind::ConstTagged(bits) => AllocationValue::Constant(bits),
                    _ => {
                        return Err(crate::Unsupported::OperandShape(
                            "primitive input must be tagged",
                        ));
                    }
                },
                _ => {
                    return Err(crate::Unsupported::OperandShape(
                        "primitive input must be boxed",
                    ));
                }
            });
        }
        values
            .try_into()
            .map_err(|_| crate::Unsupported::OperandShape("primitive add arity"))
    }

    /// Read an in-range UTF-16 unit inline. The rope and surrogate paths
    /// use the original operands from canonical homes.
    pub(in crate::graph::x86_64) fn emit_string_code_at(
        &mut self,
        node: NodeId,
        code_point: bool,
        string_proved: bool,
    ) -> Result<(), crate::Unsupported> {
        let [string, key] = crate::graph::frame::probe_operands(
            self.graph,
            self.allocation,
            self.slots,
            self.graph
                .node(node)
                .inputs
                .as_slice()
                .try_into()
                .expect("string and index"),
            self.sp_delta,
        );
        let assigned = self.allocation.node(node);
        let destination = Self::gp(assigned.result.expect("code unit result"));
        let (receiver, index) = (Self::gp(assigned.inputs[0]), Self::gp(assigned.inputs[1]));
        let base = assigned.gp_temps[0];
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let read_result = if code_point { base } else { destination };
        self.emit_string_char_code_at([receiver, index, base], read_result, slow, string_proved);
        if code_point {
            dynasm!(self.ops ; .arch x64
                ; mov r10d, Rd(base) ; and r10d, 0xfc00
                ; cmp r10d, 0xd800 ; je =>slow);
        }
        if code_point {
            dynasm!(self.ops ; .arch x64 ; mov Rd(destination), Rd(base));
        }
        dynasm!(self.ops ; .arch x64 ; =>done);
        let form = AllocationValue::Constant(otter_vm::Value::boolean(code_point).to_bits());
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch x64 ; =>slow);
            codegen.emit_probe_allocation(
                node,
                abi::STUB_STRING_CODE_AT_ALLOC,
                [string, key, form],
                Some(destination),
            )?;
            dynasm!(codegen.ops ; .arch x64 ; mov Rd(destination), Rd(destination) ; jmp =>done);
            Ok(())
        });
        Ok(())
    }

    /// A registry builtin's allocating entry on the node's three operand
    /// words; a miss resumes the call it reduced. `slice` and `substring`
    /// of sequential or sliced Latin-1 storage with Int32 or absent bounds
    /// and a short result carve it from the nursery buffer first.
    pub(in crate::graph::x86_64) fn emit_native_alloc_leaf(
        &mut self,
        node: NodeId,
        stub: abi::RuntimeStubId,
    ) -> Result<(), crate::Unsupported> {
        let descriptor = otter_vm::runtime_stubs::alloc_value_stub_by_id(stub)
            .ok_or(crate::Unsupported::OperandShape(
                "graph allocating builtin entry",
            ))?
            .descriptor;
        let values = crate::graph::frame::probe_operands(
            self.graph,
            self.allocation,
            self.slots,
            self.graph
                .node(node)
                .inputs
                .as_slice()
                .try_into()
                .expect("three operands"),
            self.sp_delta,
        );
        let destination = Self::gp(
            self.allocation
                .node(node)
                .result
                .expect("allocating builtin result"),
        );
        let slice = stub == abi::STUB_STRING_SLICE_ALLOC.id;
        if !slice && stub != abi::STUB_STRING_SUBSTRING_ALLOC.id {
            return self.emit_probe_allocation(node, descriptor, values, Some(destination));
        }
        let a = self.allocation.node(node);
        let regs = LabRegisters {
            buffer: a.gp_temps[0],
            candidate: a.gp_temps[1],
            end: a.gp_temps[2],
            scratch: a.gp_temps[3],
            size: 11,
        };
        let (from, count) = (a.gp_temps[4], a.gp_temps[5]);
        let p = self.view_of(node).string_layout;
        let slow = self.ops.new_dynamic_label();
        let unit = self.ops.new_dynamic_label();
        let empty = self.ops.new_dynamic_label();
        let whole = self.ops.new_dynamic_label();
        let view = self.ops.new_dynamic_label();
        let ordered = self.ops.new_dynamic_label();
        let ready = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let [source, start, end] = values;
        let len = regs.scratch;
        let latin1 = self.ops.new_dynamic_label();
        crate::x86_64::allocation::emit_value(&mut self.ops, regs.buffer, source);
        crate::x86_64::values::emit_load_u64(
            &mut self.ops,
            10,
            otter_vm::value::tag::NOT_CELL_MASK,
        );
        dynasm!(self.ops ; .arch x64
                    ; test Rq(regs.buffer), r10 ; jnz =>slow
                    ; test Rq(regs.buffer), Rq(regs.buffer) ; jz =>slow
                    ; cmp BYTE [Rq(regs.buffer)], p.string_type_tag as i8 ; jne =>slow
                    ; mov Rd(len), [Rq(regs.buffer) + p.string_len_byte as i32]
        );
        for (register, value, default) in [(from, start, None), (count, end, Some(len))] {
            if let AllocationValue::StackInt32(byte) = value {
                dynasm!(self.ops ; .arch x64 ; movsxd Rq(register), DWORD [rsp + byte as i32]);
                continue;
            }
            if let AllocationValue::Constant(bits) = value {
                let value = otter_vm::Value::from_bits(bits);
                if let Some(integer) = value.as_i32() {
                    self.load_immediate(register, i64::from(integer) as u64);
                    continue;
                }
                if value.is_undefined() {
                    match default {
                        Some(len) => dynasm!(self.ops ; .arch x64 ; mov Rd(register), Rd(len)),
                        None => dynasm!(self.ops ; .arch x64 ; xor Rd(register), Rd(register)),
                    }
                    continue;
                }
            }
            let absent = self.ops.new_dynamic_label();
            let read = self.ops.new_dynamic_label();
            crate::x86_64::allocation::emit_value(&mut self.ops, register, value);
            self.load_immediate(10, crate::entry::VALUE_UNDEFINED);
            dynasm!(self.ops ; .arch x64
                ; cmp Rq(register), r10 ; je =>absent
                ; mov r10, Rq(register) ; sar r10, 49 ; cmp r10, -1 ; jne =>slow
                ; movsxd Rq(register), Rd(register) ; jmp =>read ; =>absent);
            match default {
                None => dynasm!(self.ops ; .arch x64 ; xor Rd(register), Rd(register)),
                Some(len) => dynasm!(self.ops ; .arch x64 ; mov Rd(register), Rd(len)),
            }
            dynasm!(self.ops ; .arch x64 ; =>read);
        }
        // Unsigned comparisons reject negative offsets.
        dynasm!(self.ops ; .arch x64
            ; cmp Rq(count), Rq(len) ; ja >normalize
            ; cmp Rq(from), Rq(count) ; jbe =>ordered ; normalize:);
        if slice {
            // A negative bound counts from the end; the range is never reversed.
            for register in [from, count] {
                dynasm!(self.ops ; .arch x64
                    ; test Rq(register), Rq(register) ; jns >positive
                    ; add Rq(register), Rq(len)
                    ; xor r10d, r10d ; cmp Rq(register), r10 ; cmovl Rq(register), r10
                    ; jmp >bounded
                    ; positive:
                    ; cmp Rq(register), Rq(len) ; cmovg Rq(register), Rq(len)
                    ; bounded:);
            }
            dynasm!(self.ops ; .arch x64
                ; sub Rq(count), Rq(from)
                ; xor r10d, r10d ; cmp Rq(count), r10 ; cmovl Rq(count), r10);
        } else {
            // Both bounds clamp to the string; a reversed pair swaps.
            for register in [from, count] {
                dynasm!(self.ops ; .arch x64
                    ; xor r10d, r10d ; cmp Rq(register), r10 ; cmovl Rq(register), r10
                    ; cmp Rq(register), Rq(len) ; cmovg Rq(register), Rq(len));
            }
            dynasm!(self.ops ; .arch x64
                ; mov r10, Rq(from)
                ; cmp Rq(from), Rq(count) ; cmovg Rq(from), Rq(count) ; cmovg Rq(count), r10
                ; sub Rq(count), Rq(from));
        }
        dynasm!(self.ops ; .arch x64
            ; jmp =>ready ; =>ordered ; sub Rq(count), Rq(from) ; =>ready
            ; test Rd(count), Rd(count) ; jz =>empty
            ; cmp Rd(count), Rd(len) ; je =>whole
            ; movzx r11d, BYTE [Rq(regs.buffer) + p.string_repr_byte as i32]
            ; cmp r11d, i32::from(p.seq_latin1_tag) ; je =>latin1
            ; cmp r11d, i32::from(p.sliced_latin1_tag) ; jne =>slow
            ; mov r10d, [Rq(regs.buffer) + p.sliced_parent_byte as i32]
            ; add Rd(from), [Rq(regs.buffer) + p.sliced_start_byte as i32]);
        self.load_immediate(11, 0xffff_ffff_0000_0000);
        dynasm!(self.ops ; .arch x64
            ; and Rq(regs.buffer), r11 ; add Rq(regs.buffer), r10 ; =>latin1
            ; cmp Rd(count), i32::from(p.short_concat_latin1) ; ja =>view
            ; lea Rq(from), [Rq(regs.buffer) + Rq(from) + p.string_body_size as i32]
            ; cmp Rd(count), 1 ; je =>unit);
        crate::x86_64::allocation::emit_substring_latin1(
            &mut self.ops,
            15,
            p,
            [from, count],
            regs,
            slow,
        );
        dynasm!(self.ops ; .arch x64
            ; mov Rq(destination), Rq(regs.candidate) ; jmp =>done
            ; =>unit ; movzx r11d, BYTE [Rq(from)]);
        crate::x86_64::string_unit::emit_cached_unit(
            &mut self.ops,
            &mut self.relocations,
            self.view,
            11,
            destination,
            slow,
        );
        dynasm!(self.ops ; .arch x64
            ; jmp =>done ; =>empty
            ; mov r11d, otter_vm::string::EMPTY_STRING_INDEX as i32);
        crate::x86_64::string_unit::emit_cached_unit(
            &mut self.ops,
            &mut self.relocations,
            self.view,
            11,
            destination,
            slow,
        );
        dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>whole);
        crate::x86_64::allocation::emit_value(&mut self.ops, destination, source);
        dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>view);
        crate::x86_64::allocation::emit_latin1_view(
            &mut self.ops,
            15,
            p,
            [from, count],
            regs,
            slow,
        );
        dynasm!(self.ops ; .arch x64
            ; mov Rq(destination), Rq(regs.candidate) ; jmp =>done ; =>slow);
        self.emit_probe_allocation(node, descriptor, values, Some(destination))?;
        dynasm!(self.ops ; .arch x64 ; =>done);
        Ok(())
    }

    /// `ToString` of a Number: a small integer's string by value, any other
    /// Number's by its bits' entry; an empty or other entry reaches the
    /// collecting Probe, which converts and fills it.
    pub(in crate::graph::x86_64) fn emit_number_to_string(
        &mut self,
        node: NodeId,
    ) -> Result<(), crate::Unsupported> {
        use otter_vm::string::number_strings as table;
        let [value] = self.primitive_operands::<1>(node)?;
        let a = self.allocation.node(node);
        let destination = Self::gp(a.result.expect("number string result"));
        let (word, strings) = (a.gp_temps[0], a.gp_temps[1]);
        let float = a.fp_temps[0];
        let slow = self.ops.new_dynamic_label();
        let double = self.ops.new_dynamic_label();
        let found = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        crate::x86_64::allocation::emit_value(&mut self.ops, word, value);
        dynasm!(self.ops ; .arch x64
            ; mov Rq(strings), [r15 + crate::entry::THREAD_OFFSET as i32]
            ; mov Rq(strings), [Rq(strings) + crate::entry::VM_THREAD_NUMBER_STRINGS_OFFSET as i32]
            ; test Rq(strings), Rq(strings)
            ; jz =>slow
            ; mov r10, Rq(word) ; sar r10, 49 ; cmp r10, -1 ; jne =>double
            ; mov r10d, Rd(word)
            ; cmp r10d, table::NUMBER_STRINGS_SMALL as i32
            ; jae =>double
            ; mov r10, [Rq(strings) + r10 * 8]
            ; jmp =>found
            ; =>double
        );
        super::super::scalar::conversions::emit_tagged_number_to_float(
            &mut self.ops,
            word,
            float,
            slow,
        );
        dynasm!(self.ops ; .arch x64
            ; movq r10, Rx(float)
            ; mov r11, r10 ; shr r11, 32 ; xor r11, r10
            ; and r11d, (table::NUMBER_STRINGS_ENTRIES - 1) as i32
            ; shl r11, table::NUMBER_STRING_ENTRY_SHIFT as i8
            ; add r11, Rq(strings)
            ; cmp r10, [r11 + table::NUMBER_STRINGS_ENTRIES_BYTE as i32]
            ; jne =>slow
            ; mov r10, [r11 + (table::NUMBER_STRINGS_ENTRIES_BYTE
                + table::NUMBER_STRING_ENTRY_STRING_BYTE) as i32]
            ; =>found
        );
        self.load_immediate(11, crate::entry::VALUE_UNDEFINED);
        dynasm!(self.ops ; .arch x64
            ; cmp r10, r11
            ; je =>slow
            ; mov Rq(destination), r10
            ; jmp =>done
            ; =>slow
        );
        let undefined = AllocationValue::Constant(crate::entry::VALUE_UNDEFINED);
        self.emit_probe_allocation(
            node,
            abi::STUB_NUMBER_TO_STRING_ALLOC,
            [value, undefined, undefined],
            Some(destination),
        )?;
        dynasm!(self.ops ; .arch x64 ; =>done);
        Ok(())
    }

    pub(in crate::graph::x86_64) fn emit_string_latin1_packet(
        &mut self,
        node: NodeId,
        count: u8,
    ) -> Result<(), crate::Unsupported> {
        let [packed] = self.primitive_operands(node)?;
        let assigned = self.allocation.node(node);
        let destination = Self::gp(assigned.result.expect("short Latin-1 string"));
        let regs = LabRegisters {
            buffer: assigned.gp_temps[0],
            candidate: assigned.gp_temps[1],
            end: assigned.gp_temps[2],
            scratch: assigned.gp_temps[3],
            size: 11,
        };
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        crate::x86_64::allocation::emit_latin1_packet(
            &mut self.ops,
            15,
            self.view.string_layout,
            packed,
            count,
            regs,
            slow,
        );
        dynasm!(self.ops ; .arch x64 ; mov Rq(destination), Rq(regs.candidate) ; jmp =>done ; =>slow);
        self.emit_probe_allocation(
            node,
            abi::STUB_STRING_LATIN1_PACKET_ALLOC,
            [
                packed,
                AllocationValue::Constant(otter_vm::Value::number_i32(i32::from(count)).to_bits()),
                AllocationValue::Constant(otter_vm::value::tag::VALUE_UNDEFINED),
            ],
            Some(destination),
        )?;
        dynasm!(self.ops ; .arch x64 ; =>done);
        Ok(())
    }

    pub(in crate::graph::x86_64) fn emit_primitive_add(
        &mut self,
        node: NodeId,
        input_strings: [bool; 2],
    ) -> Result<(), crate::Unsupported> {
        let values = self.primitive_inputs(node)?;
        let inputs = &self.graph.node(node).inputs;
        let cold = crate::graph::frame::probe_operands(
            self.graph,
            self.allocation,
            self.slots,
            [inputs[0], inputs[1]],
            self.sp_delta,
        );
        let a = self.allocation.node(node);
        let local_tail = a.inputs.get(2).copied().map(Self::gp);
        let unit = matches!(self.graph.node(node).kind, Kind::PrimitiveAdd { .. })
            .then(|| a.inputs.get(3).copied().map(Self::gp))
            .flatten();
        let destination = Self::gp(a.result.expect("primitive result"));
        let regs = LabRegisters {
            buffer: a.gp_temps[0],
            candidate: a.gp_temps[1],
            end: a.gp_temps[2],
            scratch: a.gp_temps[3],
            size: 11,
        };
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        if self.graph.node(node).kind == crate::graph::ir::Kind::AppendArrayCharCodes {
            let span = Self::gp(a.inputs[4]);
            let inputs = &self.graph.node(node).inputs;
            let args = crate::graph::frame::probe_operands(
                self.graph,
                self.allocation,
                self.slots,
                [inputs[0], inputs[3], inputs[4]],
                self.sp_delta,
            );
            let scalar = self.ops.new_dynamic_label();
            dynasm!(self.ops ; .arch x64 ; cmp Rd(span), 1 ; je =>scalar);
            self.emit_probe_allocation(
                node,
                abi::STUB_STRING_ARRAY_SPAN_ALLOC,
                args,
                Some(destination),
            )?;
            self.emit_array_char_code_span_charge(span, regs.scratch);
            dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>scalar);
        }
        // If a proven String participates, this source add cannot be numeric.
        if !input_strings[0] && !input_strings[1] {
            let float = a.fp_temps[0];
            let strings = self.ops.new_dynamic_label();
            crate::x86_64::allocation::emit_value(&mut self.ops, regs.buffer, values[0]);
            crate::x86_64::allocation::emit_value(&mut self.ops, regs.end, values[1]);
            super::super::scalar::conversions::emit_tagged_number_to_float(
                &mut self.ops,
                regs.buffer,
                float,
                strings,
            );
            super::super::scalar::conversions::emit_tagged_number_to_float(
                &mut self.ops,
                regs.end,
                15,
                strings,
            );
            dynasm!(self.ops ; .arch x64 ; addsd Rx(float),xmm15);
            self.emit_box_float64(node, destination, float);
            dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>strings);
        }

        let latin1_lengths = [0, 1].map(|index| {
            crate::graph::string_values::fixed_latin1_width(
                self.graph,
                self.graph.node(node).inputs[index],
            )
        });
        let cacheable = crate::graph::string_values::cacheable_concat(self.graph, node)
            && latin1_lengths == [0; 2]
            && local_tail.is_none();
        if cacheable {
            super::concat_cache::emit_hit(&mut self.ops, values, regs, destination, done);
        }
        let source = self.view_of(node);
        let layout = source.string_layout;
        let barrier_layout = source.gc_barrier;
        let site = source
            .literal_allocations
            .sites
            .get(&self.graph.node(node).pc)
            .copied()
            .unwrap_or_default();
        if site.mode == JitSiteMode::Track {
            // A tenured site leaves before any effect and recompiles old.
            let exit = self.eager_exit(node, DeoptReason::AllocationSiteDecided);
            self.load_immediate(10, site.record);
            dynasm!(self.ops ; .arch x64
                ; cmp BYTE [r10 + JIT_SITE_DECISION_OFFSET as i32], JIT_SITE_TENURE as i8
                ; je =>exit);
        }
        if let Some(proof) = local_tail {
            if latin1_lengths[1] == 0 {
                // Do not publish an ownership proof for a borrowed identity.
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                crate::x86_64::allocation::emit_value(&mut self.ops, regs.end, values[1]);
                dynasm!(self.ops ; .arch x64
                    ; cmp BYTE [Rq(regs.end) + layout.string_repr_byte as i32], layout.seq_latin1_tag as i8
                    ; jne =>exit
                    ; mov r10d, [Rq(regs.end) + layout.string_len_byte as i32]
                    ; dec r10d ; cmp r10d, 3 ; ja =>exit);
            }
            let ordinary = self.ops.new_dynamic_label();
            dynasm!(self.ops ; .arch x64 ; test Rd(proof), Rd(proof) ; jz =>ordinary);
            crate::x86_64::allocation::emit_reuse_latin1_tail(
                &mut self.ops,
                layout,
                values,
                latin1_lengths[1],
                unit,
                regs,
                ordinary,
            );
            dynasm!(self.ops ; .arch x64 ; mov Rq(destination), Rq(regs.buffer) ; jmp =>done ; =>ordinary);
        }
        let old_cons = crate::x86_64::allocation::emit_concat(
            &mut self.ops,
            15,
            layout,
            crate::allocation::ConcatInputs {
                values,
                input_strings,
                latin1_lengths,
                reserve_private_tail: local_tail.is_some() && latin1_lengths[1] != 0,
                buffer_short_suffix: local_tail.is_some()
                    || input_strings == [true, true]
                        && crate::graph::string_values::buffer_short_suffix(self.graph, node),
            },
            regs,
            ConcatPlacement::Site(site),
            slow,
        );
        if let Some(old_cons) = old_cons {
            // Finish both barriers before publishing the result or memo.
            let initialized = self.ops.new_dynamic_label();
            dynasm!(self.ops ; .arch x64 ; jmp =>initialized ; =>old_cons);
            crate::x86_64::allocation::emit_value(&mut self.ops, regs.buffer, values[0]);
            crate::x86_64::allocation::emit_value(&mut self.ops, regs.end, values[1]);
            self.emit_cell_edge_barrier(
                node,
                regs.candidate,
                regs.buffer,
                &[regs.candidate, regs.end],
            );
            self.emit_cell_edge_barrier(node, regs.candidate, regs.end, &[regs.candidate]);
            dynasm!(self.ops ; .arch x64 ; =>initialized);
        }
        if cacheable {
            super::concat_cache::emit_record(
                &mut self.ops,
                values,
                regs,
                regs.candidate,
                barrier_layout,
            );
        }
        dynasm!(self.ops ; .arch x64
            ; mov Rq(destination), Rq(regs.candidate)
            ; =>done);
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch x64 ; =>slow);
            codegen.emit_probe_allocation(
                node,
                abi::STUB_STRING_CONCAT_ALLOC,
                [
                    cold[0],
                    cold[1],
                    AllocationValue::Constant(if cacheable {
                        ConcatPlacement::stub_operand(site)
                    } else {
                        ConcatPlacement::uncached_stub_operand(site)
                    }),
                ],
                Some(destination),
            )?;
            dynasm!(codegen.ops ; .arch x64 ; jmp =>done);
            Ok(())
        });
        Ok(())
    }
    /// A BigInt binary operator. Operands that fit `i64` take the inline
    /// BigInt64 path, whose result is carved in the buffer; every other
    /// case, and any overflow, reaches the allocating Probe, which exits to
    /// the source instruction for a non-BigInt operand or a throwing operator.
    /// Division and remainder keep the Probe: `idiv` owns `rax`/`rdx`.
    pub(in crate::graph::x86_64) fn emit_bigint_binary(
        &mut self,
        node: NodeId,
        operator: otter_vm::bigint::ops::Operator,
    ) -> Result<(), crate::Unsupported> {
        use otter_vm::bigint::ops::Operator;
        let [lhs, rhs] = self.primitive_inputs(node)?;
        let a = self.allocation.node(node);
        let destination = Self::gp(a.result.expect("bigint result"));
        let [x, y, result, candidate, scratch] = [
            a.gp_temps[0],
            a.gp_temps[1],
            a.gp_temps[2],
            a.gp_temps[3],
            a.gp_temps[4],
        ];
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let inline = !matches!(
            operator,
            Operator::Div | Operator::Rem | Operator::Shl | Operator::Shr
        );
        if inline {
            crate::x86_64::allocation::emit_value(&mut self.ops, x, lhs);
            crate::x86_64::allocation::emit_value(&mut self.ops, y, rhs);
            crate::x86_64::allocation::emit_unbox_bigint64(&mut self.ops, x, 10, slow);
            crate::x86_64::allocation::emit_unbox_bigint64(&mut self.ops, y, 10, slow);
            dynasm!(self.ops ; .arch x64 ; mov Rq(result), Rq(x));
            match operator {
                Operator::Add => dynasm!(self.ops ; .arch x64 ; add Rq(result), Rq(y) ; jo =>slow),
                Operator::Sub => dynasm!(self.ops ; .arch x64 ; sub Rq(result), Rq(y) ; jo =>slow),
                Operator::Mul => dynasm!(self.ops ; .arch x64 ; imul Rq(result), Rq(y) ; jo =>slow),
                Operator::BitwiseAnd => dynasm!(self.ops ; .arch x64 ; and Rq(result), Rq(y)),
                Operator::BitwiseOr => dynasm!(self.ops ; .arch x64 ; or Rq(result), Rq(y)),
                Operator::BitwiseXor => dynasm!(self.ops ; .arch x64 ; xor Rq(result), Rq(y)),
                Operator::Div | Operator::Rem | Operator::Shl | Operator::Shr => {
                    unreachable!("these operators take the Probe")
                }
            }
            let regs = LabRegisters {
                buffer: x,
                candidate,
                end: y,
                scratch,
                size: 11,
            };
            crate::x86_64::allocation::emit_bigint64(&mut self.ops, 15, result, 10, regs, slow);
            dynasm!(self.ops ; .arch x64 ; mov Rq(destination), Rq(candidate) ; jmp =>done);
        }
        dynasm!(self.ops ; .arch x64 ; =>slow);
        let code = otter_vm::Value::number_i32(i32::from(operator as u8)).to_bits();
        self.emit_probe_allocation(
            node,
            abi::STUB_BIGINT_BINARY_ALLOC,
            [lhs, rhs, AllocationValue::Constant(code)],
            Some(destination),
        )?;
        dynasm!(self.ops ; .arch x64 ; =>done);
        Ok(())
    }
    pub(in crate::graph::x86_64) fn emit_primitive_compare(
        &mut self,
        node: NodeId,
        condition: Condition,
    ) -> Result<(), crate::Unsupported> {
        let literal =
            crate::graph::string_values::ordered_unit_literal(self.graph, node, |operand| {
                self.view_of(operand)
            });
        if let Some((literal_index, unit)) = literal {
            let loc = self.allocation.node(node);
            let receiver = Self::gp(loc.inputs[1 - literal_index]);
            let destination = Self::gp(loc.result.expect("primitive order result"));
            let order = if literal_index == 0 {
                condition.reverse_operands()
            } else {
                condition
            };
            let p = self.view_of(node).string_layout;
            let cold = self.ops.new_dynamic_label();
            let empty = self.ops.new_dynamic_label();
            let done = self.ops.new_dynamic_label();
            self.emit_cell_guard(receiver, cold);
            dynasm!(self.ops ; .arch x64
                ; cmp BYTE [Rq(receiver)], p.string_type_tag as i8 ; jne =>cold
                ; mov r11d, [Rq(receiver) + p.string_len_byte as i32] ; test r11d, r11d ; jz =>empty
                ; movzx r10d, BYTE [Rq(receiver) + p.string_repr_byte as i32]
                ; cmp r10d, i32::from(p.seq_latin1_tag) ; jne >wide
                ; movzx r10d, BYTE [Rq(receiver) + p.string_body_size as i32] ; jmp >compare
                ; wide:
                ; cmp r10d, i32::from(p.seq_flat_tag) ; jne =>cold
                ; movzx r10d, WORD [Rq(receiver) + p.string_body_size as i32]
                ; compare:
                ; cmp r10d, i32::from(unit) ; jne >decided
                ; cmp r11d, 1
                ; decided:);
            match order {
                Condition::Equal => dynasm!(self.ops ; .arch x64 ; sete r11b),
                Condition::NotEqual => dynasm!(self.ops ; .arch x64 ; setne r11b),
                Condition::Less => dynasm!(self.ops ; .arch x64 ; setb r11b),
                Condition::LessEqual => dynasm!(self.ops ; .arch x64 ; setbe r11b),
                Condition::Greater => dynasm!(self.ops ; .arch x64 ; seta r11b),
                Condition::GreaterEqual => dynasm!(self.ops ; .arch x64 ; setae r11b),
            }
            dynasm!(self.ops ; .arch x64
                ; movzx Rd(destination), r11b ; or Rq(destination), crate::entry::VALUE_FALSE as i32
                ; jmp =>done ; =>empty);
            let empty_is_true = matches!(
                order,
                Condition::NotEqual | Condition::Less | Condition::LessEqual
            );
            self.load_immediate(
                destination,
                crate::entry::VALUE_FALSE | u64::from(empty_is_true),
            );
            dynasm!(self.ops ; .arch x64 ; =>done);
            self.defer(move |codegen| {
                dynasm!(codegen.ops ; .arch x64 ; =>cold);
                codegen.emit_primitive_order_leaf(node, condition);
                dynasm!(codegen.ops ; .arch x64 ; jmp =>done);
                Ok(())
            });
        } else {
            self.emit_primitive_order_leaf(node, condition);
        }
        Ok(())
    }

    fn emit_primitive_order_leaf(&mut self, node: NodeId, condition: Condition) {
        let loc = self.allocation.node(node);
        let a = Self::gp(loc.inputs[0]);
        let b = Self::gp(loc.inputs[1]);
        let destination = Self::gp(loc.result.expect("primitive order result"));
        let live = self.allocation.live_registers(node);
        let saved = self.emit_save_registers(live);
        dynasm!(self.ops ; .arch x64 ; mov r10,Rq(a) ; mov r11,Rq(b) ; mov rsi,r10 ; mov rdx,r11
            ; mov rdi,[r15+crate::entry::THREAD_OFFSET as i32] ; mov rdi,[rdi+VM_THREAD_GC_HEAP_OFFSET as i32]);
        self.emit_scalar_vm_leaf(
            abi::STUB_PRIMITIVE_STRING_ORDER,
            otter_vm::runtime_stubs::PRIMITIVE_STRING_ORDER.entry_addr() as u64,
        );
        dynasm!(self.ops ; .arch x64 ; mov r10,rax ; mov r11,rdx);
        self.emit_restore_registers(live, saved);
        let success = self.ops.new_dynamic_label();
        let miss = self.eager_exit(node, super::super::DeoptReason::WrongType);
        let fatal = self.fatal;
        dynasm!(self.ops ; .arch x64 ; test r11,r11 ; jz =>success
            ; cmp r11,abi::NativeResultStatus::SideExit as i32 ; je =>miss ; jmp =>fatal ; =>success);
        // The VM result is tagged Int32; compare only its signed payload.
        match condition {
            Condition::Equal => dynasm!(self.ops ; .arch x64 ; cmp r10d,0 ; sete r11b),
            Condition::NotEqual => dynasm!(self.ops ; .arch x64 ; cmp r10d,0 ; setne r11b),
            Condition::Less => dynasm!(self.ops ; .arch x64 ; cmp r10d,0 ; setl r11b),
            Condition::LessEqual => dynasm!(self.ops ; .arch x64 ; cmp r10d,0 ; setle r11b),
            Condition::Greater => dynasm!(self.ops ; .arch x64 ; cmp r10d,1 ; sete r11b),
            Condition::GreaterEqual => dynasm!(self.ops ; .arch x64 ; cmp r10d,1 ; setbe r11b),
        }
        dynasm!(self.ops ; .arch x64 ; movzx Rd(destination),r11b ; or Rq(destination),crate::entry::VALUE_FALSE as i32);
    }
}
