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
use crate::template::arm64::values::emit_load_symbol_u64;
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
    pub(in crate::graph::arm64) fn emit_string_code_at(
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
            dynasm!(self.ops ; .arch aarch64
                ; and w16, W(base), #0xfc00 ; mov w17, #0xd800
                ; cmp w16, w17 ; b.eq =>slow);
        }
        if code_point {
            dynasm!(self.ops ; .arch aarch64 ; mov W(destination), W(base));
        }
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        let form = AllocationValue::Constant(otter_vm::Value::boolean(code_point).to_bits());
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch aarch64 ; =>slow);
            codegen.emit_probe_allocation(
                node,
                abi::STUB_STRING_CODE_AT_ALLOC,
                [string, key, form],
                Some(destination),
            )?;
            dynasm!(codegen.ops ; .arch aarch64 ; mov W(destination), W(destination) ; b =>done);
            Ok(())
        });
        Ok(())
    }

    /// A registry builtin's allocating entry on the node's three operand
    /// words; a miss resumes the call it reduced. `slice` and `substring`
    /// of sequential or sliced Latin-1 storage with Int32 or absent bounds
    /// and a short result carve it from the nursery buffer first.
    pub(in crate::graph::arm64) fn emit_native_alloc_leaf(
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
            size: 17,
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
        crate::arm64::allocation::emit_value(&mut self.ops, regs.buffer, source);
        dynasm!(self.ops ; .arch aarch64
                    ; tst X(regs.buffer), #0xfffe_0000_0000_0007 ; b.ne =>slow
                    ; cbz X(regs.buffer), =>slow
                    ; ldrb w17, [X(regs.buffer)] ; cmp w17, u32::from(p.string_type_tag) ; b.ne =>slow
                    ; ldr W(len), [X(regs.buffer), p.string_len_byte]
        );
        for (register, value, default) in [(from, start, None), (count, end, Some(len))] {
            if let AllocationValue::StackInt32(byte) = value {
                if byte <= 16380 && byte.is_multiple_of(4) {
                    dynasm!(self.ops ; .arch aarch64 ; ldrsw X(register), [sp, byte]);
                } else {
                    self.load_immediate(register, u64::from(byte));
                    dynasm!(self.ops ; .arch aarch64
                        ; add XSP(register), sp, X(register)
                        ; ldrsw X(register), [X(register)]);
                }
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
                        Some(len) => dynasm!(self.ops ; .arch aarch64 ; mov W(register), W(len)),
                        None => dynasm!(self.ops ; .arch aarch64 ; mov W(register), wzr),
                    }
                    continue;
                }
            }
            let absent = self.ops.new_dynamic_label();
            let read = self.ops.new_dynamic_label();
            crate::arm64::allocation::emit_value(&mut self.ops, register, value);
            self.load_immediate(16, crate::entry::VALUE_UNDEFINED);
            dynasm!(self.ops ; .arch aarch64
                ; cmp X(register), x16 ; b.eq =>absent
                ; asr x16, X(register), super::super::INT32_TAG_SHIFT
                ; cmn x16, 1 ; b.ne =>slow
                ; sxtw X(register), W(register) ; b =>read ; =>absent);
            match default {
                None => dynasm!(self.ops ; .arch aarch64 ; mov X(register), xzr),
                Some(len) => dynasm!(self.ops ; .arch aarch64 ; mov W(register), W(len)),
            }
            dynasm!(self.ops ; .arch aarch64 ; =>read);
        }
        // Ordinary ordered, in-range bounds need only a subtraction. Unsigned
        // comparisons reject negative offsets before converting them.
        dynasm!(self.ops ; .arch aarch64
            ; cmp X(count), X(len)
            ; ccmp X(from), X(count), #2, ls
            ; b.ls =>ordered);
        if slice {
            // A negative bound counts from the end; the range is never reversed.
            for register in [from, count] {
                dynasm!(self.ops ; .arch aarch64
                    ; tbz X(register), 63, >positive
                    ; add X(register), X(register), X(len)
                    ; cmp X(register), xzr ; csel X(register), X(register), xzr, gt
                    ; b >bounded
                    ; positive:
                    ; cmp X(register), X(len) ; csel X(register), X(register), X(len), lt
                    ; bounded:);
            }
            dynasm!(self.ops ; .arch aarch64
                ; subs X(count), X(count), X(from) ; csel X(count), X(count), xzr, gt);
        } else {
            // Both bounds clamp to the string; a reversed pair swaps.
            for register in [from, count] {
                dynasm!(self.ops ; .arch aarch64
                    ; cmp X(register), xzr ; csel X(register), X(register), xzr, gt
                    ; cmp X(register), X(len) ; csel X(register), X(register), X(len), lt);
            }
            dynasm!(self.ops ; .arch aarch64
                ; cmp X(from), X(count)
                ; csel x16, X(from), X(count), lt
                ; csel X(count), X(count), X(from), lt
                ; mov X(from), x16
                ; sub X(count), X(count), X(from));
        }
        // Empty and whole ranges need no payload read. A partial range
        // of a pre-existing view folds its start into the sequential parent.
        dynasm!(self.ops ; .arch aarch64
            ; b =>ready ; =>ordered ; sub X(count), X(count), X(from) ; =>ready
            ; cbz W(count), =>empty
            ; cmp W(count), W(len) ; b.eq =>whole
            ; ldrb w17, [X(regs.buffer), p.string_repr_byte]
            ; cmp w17, u32::from(p.seq_latin1_tag) ; b.eq >latin1
            ; cmp w17, u32::from(p.sliced_latin1_tag) ; b.ne =>slow
            ; ldp w16, w17, [X(regs.buffer), p.sliced_parent_byte as i32]
            ; and XSP(regs.buffer), X(regs.buffer), #0xffff_ffff_0000_0000
            ; add X(regs.buffer), X(regs.buffer), x16
            ; add W(from), W(from), w17
            ; latin1:
            ; cmp WSP(count), u32::from(p.short_concat_latin1) ; b.hi =>view
            ; add XSP(from), XSP(regs.buffer), W(from), uxtw
            ; add XSP(from), XSP(from), p.string_body_size
            ; cmp WSP(count), 1 ; b.eq =>unit);
        crate::arm64::allocation::emit_substring_latin1(
            &mut self.ops,
            20,
            p,
            [from, count],
            regs,
            slow,
        );
        dynasm!(self.ops ; .arch aarch64
            ; mov X(destination), X(regs.candidate) ; b =>done
            ; =>unit ; ldrb w17, [X(from)]);
        crate::arm64::string_unit::emit_cached_unit(
            &mut self.ops,
            &mut self.relocations,
            self.view,
            17,
            destination,
            slow,
        );
        dynasm!(self.ops ; .arch aarch64
            ; b =>done ; =>empty
            ; movz w17, otter_vm::string::EMPTY_STRING_INDEX as u32);
        crate::arm64::string_unit::emit_cached_unit(
            &mut self.ops,
            &mut self.relocations,
            self.view,
            17,
            destination,
            slow,
        );
        dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>whole);
        crate::arm64::allocation::emit_value(&mut self.ops, destination, source);
        dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>view);
        crate::arm64::allocation::emit_latin1_view(&mut self.ops, 20, p, [from, count], regs, slow);
        dynasm!(self.ops ; .arch aarch64
            ; mov X(destination), X(regs.candidate) ; b =>done ; =>slow);
        self.emit_probe_allocation(node, descriptor, values, Some(destination))?;
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }

    /// `ToString` of a Number: a small integer's string by value, any other
    /// Number's by its bits' entry; an empty or other entry reaches the
    /// collecting Probe, which converts and fills it.
    pub(in crate::graph::arm64) fn emit_number_to_string(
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
        crate::arm64::allocation::emit_value(&mut self.ops, word, value);
        dynasm!(self.ops ; .arch aarch64
            ; ldr X(strings), [x20, crate::entry::THREAD_OFFSET]
            ; ldr X(strings), [X(strings), crate::entry::VM_THREAD_NUMBER_STRINGS_OFFSET]
            ; cbz X(strings), =>slow
            ; asr x16, X(word), super::super::INT32_TAG_SHIFT
            ; cmn x16, 1
            ; b.ne =>double
            ; mov w16, W(word)
            ; cmp w16, table::NUMBER_STRINGS_SMALL as u32
            ; b.hs =>double
            ; ldr x16, [X(strings), x16, lsl 3]
            ; b =>found
            ; =>double
        );
        self.emit_tagged_to_float(word, float, slow);
        dynasm!(self.ops ; .arch aarch64
            ; fmov x16, D(float)
            ; eor x17, x16, x16, lsr 32
            ; and x17, x17, (table::NUMBER_STRINGS_ENTRIES - 1) as u64
            ; add x17, X(strings), x17, lsl table::NUMBER_STRING_ENTRY_SHIFT
            ; ldr X(word), [x17, table::NUMBER_STRINGS_ENTRIES_BYTE as u32]
            ; cmp X(word), x16
            ; b.ne =>slow
            ; ldr x16, [x17, (table::NUMBER_STRINGS_ENTRIES_BYTE
                + table::NUMBER_STRING_ENTRY_STRING_BYTE) as u32]
            ; =>found
        );
        self.load_immediate(17, crate::entry::VALUE_UNDEFINED);
        dynasm!(self.ops ; .arch aarch64
            ; cmp x16, x17
            ; b.eq =>slow
            ; mov X(destination), x16
            ; b =>done
            ; =>slow
        );
        let undefined = AllocationValue::Constant(crate::entry::VALUE_UNDEFINED);
        self.emit_probe_allocation(
            node,
            abi::STUB_NUMBER_TO_STRING_ALLOC,
            [value, undefined, undefined],
            Some(destination),
        )?;
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }

    pub(in crate::graph::arm64) fn emit_string_latin1_packet(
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
            size: 17,
        };
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        crate::arm64::allocation::emit_latin1_packet(
            &mut self.ops,
            20,
            self.view.string_layout,
            packed,
            count,
            regs,
            slow,
        );
        dynasm!(self.ops ; .arch aarch64 ; mov X(destination), X(regs.candidate) ; b =>done ; =>slow);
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
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }

    pub(in crate::graph::arm64) fn emit_primitive_add(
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
            size: 17,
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
            dynasm!(self.ops ; .arch aarch64 ; cmp WSP(span), 1 ; b.eq =>scalar);
            self.emit_probe_allocation(
                node,
                abi::STUB_STRING_ARRAY_SPAN_ALLOC,
                args,
                Some(destination),
            )?;
            self.emit_array_char_code_span_charge(span, regs.scratch);
            dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>scalar);
        }
        // If a proven String participates, this source add cannot be numeric.
        if !input_strings[0] && !input_strings[1] {
            let float = a.fp_temps[0];
            let strings = self.ops.new_dynamic_label();
            crate::arm64::allocation::emit_value(&mut self.ops, regs.buffer, values[0]);
            crate::arm64::allocation::emit_value(&mut self.ops, regs.end, values[1]);
            self.emit_tagged_to_float(regs.buffer, float, strings);
            self.emit_tagged_to_float(regs.end, 31, strings);
            dynasm!(self.ops ; .arch aarch64 ; fadd D(float),D(float),d31);
            self.emit_box_float64(float, destination);
            dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>strings);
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
            self.load_immediate(16, site.record);
            dynasm!(self.ops ; .arch aarch64
                ; ldrb w17, [x16, JIT_SITE_DECISION_OFFSET]
                ; cmp w17, u32::from(JIT_SITE_TENURE) ; b.eq =>exit);
        }
        if let Some(proof) = local_tail {
            if latin1_lengths[1] == 0 {
                // A successful append owns every buffered result. Empty or
                // nonsequential suffixes could return a borrowed identity.
                let exit = self.eager_exit(node, DeoptReason::WrongType);
                crate::arm64::allocation::emit_value(&mut self.ops, regs.end, values[1]);
                dynasm!(self.ops ; .arch aarch64
                    ; ldrb w16, [X(regs.end), layout.string_repr_byte]
                    ; cmp w16, u32::from(layout.seq_latin1_tag) ; b.ne =>exit
                    ; ldr w16, [X(regs.end), layout.string_len_byte]
                    ; sub w16, w16, #1 ; cmp w16, #3 ; b.hi =>exit);
            }
            let ordinary = self.ops.new_dynamic_label();
            dynasm!(self.ops ; .arch aarch64 ; cbz W(proof), =>ordinary);
            crate::arm64::allocation::emit_reuse_latin1_tail(
                &mut self.ops,
                layout,
                values,
                latin1_lengths[1],
                unit,
                regs,
                ordinary,
            );
            dynasm!(self.ops ; .arch aarch64 ; mov X(destination), X(regs.buffer) ; b =>done ; =>ordinary);
        }
        let old_cons = crate::arm64::allocation::emit_concat(
            &mut self.ops,
            20,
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
            dynasm!(self.ops ; .arch aarch64 ; b =>initialized ; =>old_cons);
            crate::arm64::allocation::emit_value(&mut self.ops, regs.buffer, values[0]);
            crate::arm64::allocation::emit_value(&mut self.ops, regs.end, values[1]);
            self.emit_write_barrier_keeping(
                node,
                regs.candidate,
                regs.buffer,
                &[regs.candidate, regs.end],
            );
            self.emit_write_barrier_keeping(node, regs.candidate, regs.end, &[regs.candidate]);
            dynasm!(self.ops ; .arch aarch64 ; =>initialized);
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
        dynasm!(self.ops ; .arch aarch64
            ; mov X(destination), X(regs.candidate)
            ; =>done);
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch aarch64 ; =>slow);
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
            dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
            Ok(())
        });
        Ok(())
    }
    /// A BigInt binary operator. Operands that fit `i64` take the inline
    /// BigInt64 path, whose result is carved in the buffer; every other
    /// case, and any overflow, reaches the allocating Probe, which exits to
    /// the source instruction for a non-BigInt operand or a throwing operator.
    pub(in crate::graph::arm64) fn emit_bigint_binary(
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
        if !matches!(operator, Operator::Shl | Operator::Shr) {
            crate::arm64::allocation::emit_value(&mut self.ops, x, lhs);
            crate::arm64::allocation::emit_value(&mut self.ops, y, rhs);
            crate::arm64::allocation::emit_unbox_bigint64(&mut self.ops, x, 16, slow);
            crate::arm64::allocation::emit_unbox_bigint64(&mut self.ops, y, 16, slow);
            match operator {
                Operator::Add => dynasm!(self.ops ; .arch aarch64
                    ; adds X(result), X(x), X(y) ; b.vs =>slow),
                Operator::Sub => dynasm!(self.ops ; .arch aarch64
                    ; subs X(result), X(x), X(y) ; b.vs =>slow),
                Operator::Mul => dynasm!(self.ops ; .arch aarch64
                    ; mul X(result), X(x), X(y) ; smulh x16, X(x), X(y)
                    ; cmp x16, X(result), asr 63 ; b.ne =>slow),
                // Zero divisors throw and `i64::MIN / -1` leaves `i64`.
                Operator::Div => dynasm!(self.ops ; .arch aarch64
                    ; cbz X(y), =>slow ; cmn XSP(y), 1 ; b.ne >divide
                    ; negs x16, X(x) ; b.vs =>slow
                    ; divide: ; sdiv X(result), X(x), X(y)),
                Operator::Rem => dynasm!(self.ops ; .arch aarch64
                    ; cbz X(y), =>slow ; sdiv x16, X(x), X(y)
                    ; msub X(result), x16, X(y), X(x)),
                Operator::BitwiseAnd => {
                    dynasm!(self.ops ; .arch aarch64 ; and X(result), X(x), X(y))
                }
                Operator::BitwiseOr => {
                    dynasm!(self.ops ; .arch aarch64 ; orr X(result), X(x), X(y))
                }
                Operator::BitwiseXor => {
                    dynasm!(self.ops ; .arch aarch64 ; eor X(result), X(x), X(y))
                }
                Operator::Shl | Operator::Shr => unreachable!("shifts take the Probe"),
            }
            let regs = LabRegisters {
                buffer: x,
                candidate,
                end: y,
                scratch,
                size: 17,
            };
            crate::arm64::allocation::emit_bigint64(&mut self.ops, 20, result, 16, regs, slow);
            dynasm!(self.ops ; .arch aarch64 ; mov X(destination), X(candidate) ; b =>done);
        }
        dynasm!(self.ops ; .arch aarch64 ; =>slow);
        let code = otter_vm::Value::number_i32(i32::from(operator as u8)).to_bits();
        self.emit_probe_allocation(
            node,
            abi::STUB_BIGINT_BINARY_ALLOC,
            [lhs, rhs, AllocationValue::Constant(code)],
            Some(destination),
        )?;
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }
    pub(in crate::graph::arm64) fn emit_primitive_compare(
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
            self.emit_cell_receiver(receiver, cold);
            dynasm!(self.ops ; .arch aarch64
                ; ldrb w16, [X(receiver)] ; cmp w16, u32::from(p.string_type_tag) ; b.ne =>cold
                ; ldr w17, [X(receiver), p.string_len_byte] ; cbz w17, =>empty
                ; ldrb w16, [X(receiver), p.string_repr_byte]
                ; cmp w16, u32::from(p.seq_latin1_tag) ; b.ne >wide
                ; ldrb w16, [X(receiver), p.string_body_size] ; b >compare
                ; wide:
                ; cmp w16, u32::from(p.seq_flat_tag) ; b.ne =>cold
                ; ldrh w16, [X(receiver), p.string_body_size]
                ; compare:
                ; cmp w16, u32::from(unit) ; b.ne >decided
                ; cmp w17, #1
                ; decided:);
            match order {
                Condition::Equal => dynasm!(self.ops ; .arch aarch64 ; cset W(destination), eq),
                Condition::NotEqual => dynasm!(self.ops ; .arch aarch64 ; cset W(destination), ne),
                Condition::Less => dynasm!(self.ops ; .arch aarch64 ; cset W(destination), lo),
                Condition::LessEqual => dynasm!(self.ops ; .arch aarch64 ; cset W(destination), ls),
                Condition::Greater => dynasm!(self.ops ; .arch aarch64 ; cset W(destination), hi),
                Condition::GreaterEqual => {
                    dynasm!(self.ops ; .arch aarch64 ; cset W(destination), hs)
                }
            }
            dynasm!(self.ops ; .arch aarch64
                ; orr XSP(destination), X(destination), crate::entry::VALUE_FALSE
                ; b =>done ; =>empty);
            let empty_is_true = matches!(
                order,
                Condition::NotEqual | Condition::Less | Condition::LessEqual
            );
            self.load_immediate(
                destination,
                crate::entry::VALUE_FALSE | u64::from(empty_is_true),
            );
            dynasm!(self.ops ; .arch aarch64 ; =>done);
            self.defer(move |codegen| {
                dynasm!(codegen.ops ; .arch aarch64 ; =>cold);
                codegen.emit_primitive_order_leaf(node, condition);
                dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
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
        dynasm!(self.ops ; .arch aarch64 ; mov x16,X(a) ; mov x17,X(b) ; mov x1,x16 ; mov x2,x17
            ; ldr x0,[x20,crate::entry::THREAD_OFFSET] ; ldr x0,[x0,VM_THREAD_GC_HEAP_OFFSET]);
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            16,
            otter_vm::runtime_stubs::PRIMITIVE_STRING_ORDER.entry_addr() as u64,
            crate::artifact::relocation::RelocationTarget::runtime_stub(
                abi::STUB_PRIMITIVE_STRING_ORDER,
            ),
        );
        dynasm!(self.ops ; .arch aarch64 ; blr x16 ; mov x16,x0 ; mov x17,x1);
        self.emit_restore_registers(live, saved);
        let success = self.ops.new_dynamic_label();
        let miss = self.eager_exit(node, super::super::DeoptReason::WrongType);
        let miss = self.cond_target(miss);
        let fatal = self.cond_target(self.fatal);
        dynasm!(self.ops ; .arch aarch64 ; cbz x17,=>success
            ; cmp x17,#abi::NativeResultStatus::SideExit as u32 ; b.eq =>miss ; b =>fatal ; =>success);
        // Order is -1/0/1, with +2 for unordered. The latter satisfies only !=.
        match condition {
            Condition::Equal => {
                dynasm!(self.ops ; .arch aarch64 ; cmp w16,#0 ; cset W(destination),eq)
            }
            Condition::NotEqual => {
                dynasm!(self.ops ; .arch aarch64 ; cmp w16,#0 ; cset W(destination),ne)
            }
            Condition::Less => {
                dynasm!(self.ops ; .arch aarch64 ; cmp w16,#0 ; cset W(destination),lt)
            }
            Condition::LessEqual => {
                dynasm!(self.ops ; .arch aarch64 ; cmp w16,#0 ; cset W(destination),le)
            }
            Condition::Greater => {
                dynasm!(self.ops ; .arch aarch64 ; cmp w16,#1 ; cset W(destination),eq)
            }
            Condition::GreaterEqual => {
                dynasm!(self.ops ; .arch aarch64 ; cmp w16,#1 ; cset W(destination),ls)
            }
        }
        dynasm!(self.ops ; .arch aarch64 ; orr XSP(destination),X(destination),crate::entry::VALUE_FALSE);
    }
}
