//! Redundancy elimination over diamonds and loops.
//!
//! # Contents
//! - A receiver's shape read again after a diamond whose arms store only
//!   fields is the first read; a shape-changing store in one arm keeps it.
//! - A loop that writes a field keeps the field's reload in its body; one
//!   that writes another field does not.
//! - Frame states and phis read the surviving node.
//! - Merged field and context values use only proofs valid on their incoming edge.
//! - A site-relative read of one inlined body never stands for another's.
//! - A field store answers the same object's later reads of that field.
//! - Representation migration preserves decoded field values, but not maps.
//!
//! # Invariants
//! The graphs are built by hand in the pass's input form: placed blocks,
//! explicit predecessors and controls, and values defined before use.

use super::*;
use crate::graph::ir::{BranchKind, FrameState};

struct Builder {
    graph: Graph,
    blocks: Vec<BlockId>,
}

impl Builder {
    fn new(count: usize) -> Self {
        let mut graph = Graph::default();
        let blocks = (0..count).map(|_| graph.new_block()).collect();
        Self { graph, blocks }
    }

    fn node(&mut self, block: usize, kind: Kind, inputs: &[NodeId], repr: Repr) -> NodeId {
        let node = self.graph.add_node(kind, inputs, repr);
        let block = self.blocks[block];
        self.graph.node_mut(node).block = Some(block);
        self.graph.block_mut(block).body.push(node);
        node
    }

    fn control(&mut self, block: usize, kind: Kind, inputs: &[NodeId]) {
        let node = self.graph.add_node(kind, inputs, Repr::None);
        let block = self.blocks[block];
        self.graph.node_mut(node).block = Some(block);
        self.graph.block_mut(block).control = Some(node);
    }

    fn predecessors(&mut self, block: usize, predecessors: &[usize]) {
        let list = predecessors.iter().map(|&p| self.blocks[p]).collect();
        let block = self.blocks[block];
        self.graph.block_mut(block).predecessors = list;
    }

    fn jump(&mut self, from: usize, to: usize) {
        let target = self.blocks[to];
        self.control(from, Kind::Jump(target), &[]);
    }

    fn branch(&mut self, from: usize, condition: NodeId, yes: usize, no: usize) {
        let (if_true, if_false) = (self.blocks[yes], self.blocks[no]);
        self.control(
            from,
            Kind::Branch {
                kind: BranchKind::WordEqual(0),
                if_true,
                if_false,
            },
            &[condition],
        );
    }

    fn body(&self, block: usize) -> &[NodeId] {
        &self.graph.block(self.blocks[block]).body
    }
}

fn field_store(atom: u32) -> Kind {
    Kind::StoreOwnField {
        field: otter_vm::object::FieldLocation::inline(0),
        atom,
        owners: Default::default(),
    }
}

fn field_load(atom: u32) -> Kind {
    Kind::LoadOwnField {
        field: otter_vm::object::FieldLocation::inline(0),
        atom,
    }
}

/// b0: receiver, shape → b1 | b2 (each stores `field_kind`) → b3: shape.
fn diamond(arm_store: Kind) -> (Builder, NodeId, NodeId, NodeId) {
    let mut b = Builder::new(4);
    let receiver = b.node(0, Kind::InitialRegister(0), &[], Repr::Tagged);
    let shape = b.node(0, Kind::LoadReceiverShape, &[receiver], Repr::Word);
    b.branch(0, shape, 1, 2);
    let value = b.node(1, Kind::InitialRegister(1), &[], Repr::Tagged);
    b.node(1, field_store(7), &[receiver, value], Repr::None);
    b.jump(1, 3);
    b.node(2, arm_store, &[receiver, value], Repr::None);
    b.jump(2, 3);
    let again = b.node(3, Kind::LoadReceiverShape, &[receiver], Repr::Word);
    b.control(3, Kind::Return, &[again]);
    b.predecessors(1, &[0]);
    b.predecessors(2, &[0]);
    b.predecessors(3, &[1, 2]);
    (b, shape, again, receiver)
}

#[test]
fn a_shape_read_after_field_only_arms_is_the_dominating_read() {
    let (mut b, shape, again, _) = diamond(field_store(8));
    let state = b.graph.add_frame_state(FrameState {
        pc: 0,
        byte_pc: 0,
        function_id: 0,
        register_count: 1,
        registers: vec![(0, again)],
        caller: None,
    });
    let layout = b.blocks.clone();
    assert_eq!(eliminate(&mut b.graph, &layout, None), 1);
    assert!(b.body(3).is_empty(), "the reload left its block");
    let control = b.graph.block(b.blocks[3]).control.unwrap();
    assert_eq!(b.graph.node(control).inputs.as_slice(), [shape]);
    assert_eq!(b.graph.frame_state(state).registers, vec![(0, shape)]);
}

#[test]
fn a_shape_changing_arm_keeps_the_reload() {
    let store = Kind::StoreNamedProperty {
        plan: crate::graph::ir::NamedStorePlan::Programs,
        byte_pc: 0,
        owners: Default::default(),
        receiver: crate::graph::ir::NamedPropertyReceiver::Unknown,
        fresh: false,
        proved: false,
    };
    let (mut b, _, again, _) = diamond(store);
    let layout = b.blocks.clone();
    assert_eq!(eliminate(&mut b.graph, &layout, None), 0);
    assert_eq!(b.body(3), [again]);
}

/// b0: receiver, load → b1 loop header: load, store in body → back edge.
fn field_loop(stored_atom: u32) -> (Builder, NodeId, NodeId) {
    let mut b = Builder::new(3);
    let receiver = b.node(0, Kind::InitialRegister(0), &[], Repr::Tagged);
    let first = b.node(0, field_load(7), &[receiver], Repr::Tagged);
    b.jump(0, 1);
    let inner = b.node(1, field_load(7), &[receiver], Repr::Tagged);
    b.node(1, field_store(stored_atom), &[receiver, inner], Repr::None);
    b.branch(1, first, 1, 2);
    b.control(2, Kind::Return, &[first]);
    b.predecessors(1, &[0, 1]);
    b.predecessors(2, &[1]);
    let header = b.blocks[1];
    b.graph.block_mut(header).is_loop = true;
    let control = b.graph.block(header).control.unwrap();
    b.graph.node_mut(control).kind = Kind::Branch {
        kind: BranchKind::WordEqual(0),
        if_true: header,
        if_false: b.blocks[2],
    };
    (b, first, inner)
}

#[test]
fn a_loop_that_writes_the_field_keeps_its_reload() {
    let (mut b, _, inner) = field_loop(7);
    let layout = b.blocks.clone();
    assert_eq!(eliminate(&mut b.graph, &layout, None), 0);
    assert_eq!(b.body(1)[0], inner);
}

#[test]
fn a_loop_that_writes_another_field_reads_the_entry_load() {
    let (mut b, first, inner) = field_loop(8);
    let layout = b.blocks.clone();
    assert_eq!(eliminate(&mut b.graph, &layout, None), 1);
    assert!(!b.body(1).contains(&inner));
    let store = b.body(1)[0];
    assert_eq!(b.graph.node(store).inputs[1], first);
}

#[test]
fn a_site_of_one_inlined_body_never_stands_for_another_bodys() {
    // Two inlined methods each read the global at their own byte pc 5.
    let mut b = Builder::new(1);
    let first = b.node(0, Kind::LoadGlobalBinding(5), &[], Repr::Tagged);
    let second = b.node(0, Kind::LoadGlobalBinding(5), &[], Repr::Tagged);
    let same_body = b.node(0, Kind::LoadGlobalBinding(5), &[], Repr::Tagged);
    b.graph.node_mut(first).origin = 1;
    b.graph.node_mut(second).origin = 2;
    b.graph.node_mut(same_body).origin = 1;
    b.control(0, Kind::Return, &[second]);
    let layout = b.blocks.clone();
    assert_eq!(eliminate(&mut b.graph, &layout, None), 1);
    assert_eq!(b.body(0), [first, second]);
}

#[test]
fn a_field_store_answers_the_next_reads_of_the_same_field() {
    let mut b = Builder::new(2);
    let object = b.node(0, Kind::InitialRegister(0), &[], Repr::Tagged);
    let other = b.node(0, Kind::InitialRegister(1), &[], Repr::Tagged);
    let int = b.node(0, Kind::CheckedNumberToInt32, &[other], Repr::Int32);
    let tagged = b.node(0, Kind::Int32ToTagged, &[int], Repr::Tagged);
    b.node(0, field_store(7), &[object, tagged], Repr::None);
    b.jump(0, 1);
    let read_tagged = b.node(1, field_load(7), &[object], Repr::Tagged);
    let read_int = b.node(1, field_load(7), &[object], Repr::Int32);
    let elsewhere = b.node(1, field_load(7), &[other], Repr::Tagged);
    b.control(1, Kind::Return, &[read_tagged]);
    b.predecessors(1, &[0]);
    let state = b.graph.add_frame_state(FrameState {
        pc: 0,
        byte_pc: 0,
        function_id: 0,
        register_count: 2,
        registers: vec![(0, read_int), (1, elsewhere)],
        caller: None,
    });
    let layout = b.blocks.clone();
    assert_eq!(eliminate(&mut b.graph, &layout, None), 2);
    assert_eq!(b.body(1), [elsewhere], "another object's field still loads");
    let control = b.graph.block(b.blocks[1]).control.unwrap();
    assert_eq!(b.graph.node(control).inputs.as_slice(), [tagged]);
    assert_eq!(
        b.graph.frame_state(state).registers,
        vec![(0, int), (1, elsewhere)],
        "an int32 read takes the int32 the store tagged"
    );
}

#[test]
fn bounds_keep_the_strongest_dominating_check_for_one_length() {
    let mut b = Builder::new(1);
    let len = b.node(0, Kind::InitialRegister(0), &[], Repr::Word);
    let other = b.node(0, Kind::InitialRegister(1), &[], Repr::Word);
    let mut checks = Vec::new();
    for (index, length) in [
        (3, len),
        (0, len),
        (-1, len),
        (4, len),
        (2, other),
        (3, len),
    ] {
        let input = b.graph.add_node(Kind::ConstInt32(index), &[], Repr::Int32);
        checks.push(b.node(0, Kind::CheckBounds, &[input, length], Repr::None));
    }
    b.control(0, Kind::Return, &[len]);
    assert_eq!(eliminate(&mut b.graph, &b.blocks, None), 2);
    assert_eq!(
        b.body(0),
        &[len, other, checks[0], checks[2], checks[3], checks[4]]
    );
}

#[test]
fn element_forwarding_requires_lossless_storage_and_no_alias_write() {
    use JitElementRepr as E;
    for (element, repr, lossless) in [
        (E::PackedInt32, Repr::Int32, true),
        (E::Int32, Repr::Int32, true),
        (E::Float64, Repr::Float64, true),
        (E::Float32, Repr::Float64, false),
        (E::Uint32, Repr::Int32, false),
        (E::Int16, Repr::Int32, false),
        (E::Uint8Clamped, Repr::Int32, false),
        (E::Boxed, Repr::Tagged, true),
    ] {
        let mut b = Builder::new(1);
        let base = b.node(0, Kind::InitialRegister(0), &[], Repr::Word);
        let alias = b.node(0, Kind::InitialRegister(1), &[], Repr::Word);
        let index = b.node(0, Kind::InitialRegister(2), &[], Repr::Int32);
        let value = b.node(0, Kind::InitialRegister(3), &[], repr);
        let load = if element == E::Boxed {
            Kind::LoadPresentElement { exact_int32: false }
        } else {
            Kind::LoadElement(element)
        };
        b.node(
            0,
            Kind::StoreElement(element),
            &[base, index, value],
            Repr::None,
        );
        let first = b.node(0, load.clone(), &[base, index], repr);
        b.node(
            0,
            Kind::StoreElement(element),
            &[alias, index, value],
            Repr::None,
        );
        let second = b.node(0, load, &[base, index], repr);
        b.control(0, Kind::Return, &[first]);
        eliminate(&mut b.graph, &b.blocks, None);
        assert_eq!(!b.body(0).contains(&first), lossless, "{element:?}");
        assert!(b.body(0).contains(&second));
        let ret = b.graph.block(b.blocks[0]).control.unwrap();
        assert_eq!(
            b.graph.node(ret).inputs[0],
            if lossless { value } else { first }
        );
    }
}

#[test]
fn present_read_proves_own_slot_until_a_clobber() {
    let mut b = Builder::new(1);
    let base = b.node(0, Kind::InitialRegister(0), &[], Repr::Word);
    let index = b.node(0, Kind::InitialRegister(1), &[], Repr::Int32);
    let alias = b.node(0, Kind::InitialRegister(2), &[], Repr::Word);
    let value = b.node(
        0,
        Kind::LoadPresentElement { exact_int32: false },
        &[base, index],
        Repr::Tagged,
    );
    let redundant = b.node(0, Kind::CheckElementPresent, &[base, index], Repr::None);
    b.node(
        0,
        Kind::StoreElement(JitElementRepr::Boxed),
        &[alias, index, value],
        Repr::None,
    );
    let required = b.node(0, Kind::CheckElementPresent, &[base, index], Repr::None);
    b.control(0, Kind::Return, &[value]);
    assert_eq!(eliminate(&mut b.graph, &b.blocks, None), 1);
    assert!(!b.body(0).contains(&redundant));
    assert!(b.body(0).contains(&required));
}

#[test]
fn disjoint_constant_slots_require_one_base_and_one_storage_width() {
    use JitElementRepr as E;
    for (same, repr, offset, reuse) in [
        (true, E::Uint8, Some(2), true),
        (true, E::Uint8, Some(1), false),
        (true, E::Uint8, Some(65), false),
        (true, E::Uint8, None, false),
        (false, E::Uint8, Some(2), false),
        (true, E::Int16, Some(0), false),
    ] {
        let mut b = Builder::new(1);
        let base = b.node(0, Kind::InitialRegister(0), &[], Repr::Word);
        let alias = if same {
            base
        } else {
            b.node(0, Kind::InitialRegister(1), &[], Repr::Word)
        };
        let slot = b.graph.constant(Kind::ConstInt32(1));
        let target = match offset {
            None => b.node(0, Kind::InitialRegister(2), &[], Repr::Int32),
            Some(n) => b.graph.constant(Kind::ConstInt32(n)),
        };
        let load = Kind::LoadElement(E::Uint8);
        let first = b.node(0, load.clone(), &[base, slot], Repr::Int32);
        b.node(
            0,
            Kind::StoreElement(repr),
            &[alias, target, first],
            Repr::None,
        );
        let after = b.node(0, load, &[base, slot], Repr::Int32);
        b.control(0, Kind::Return, &[after]);
        eliminate(&mut b.graph, &b.blocks, None);
        assert_eq!(!b.body(0).contains(&after), reuse);
    }
}

#[test]
fn live_read_words_undo_a_clobber_before_the_sibling_is_visited() {
    let mut b = Builder::new(3);
    let base = b.node(0, Kind::InitialRegister(0), &[], Repr::Word);
    let first = (0..135)
        .map(|i| b.node(0, Kind::LoadContextSlot(i * 8), &[base], Repr::Tagged))
        .collect::<Vec<_>>();
    b.branch(0, base, 1, 2);
    b.predecessors(1, &[0]);
    b.predecessors(2, &[0]);
    for i in 0..135 {
        b.node(
            1,
            Kind::StoreContextSlot(i * 8),
            &[base, first[0]],
            Repr::None,
        );
    }
    b.control(1, Kind::Return, &[first[1]]);
    let reads = (0..135)
        .map(|i| b.node(2, Kind::LoadContextSlot(i * 8), &[base], Repr::Tagged))
        .collect::<Vec<_>>();
    b.control(2, Kind::Return, &[reads[134]]);
    assert_eq!(eliminate(&mut b.graph, &b.blocks, None), 135);
    assert!(b.body(2).is_empty());
    let ret = b.graph.block(b.blocks[2]).control.unwrap();
    assert_eq!(b.graph.node(ret).inputs[0], first[134]);
}

#[test]
fn field_join_uses_each_stored_values_proof_and_stops_at_an_alias() {
    use crate::graph::{field_joins, value_facts};
    for alias in [false, true] {
        let mut b = Builder::new(4);
        let object = b.node(0, Kind::InitialRegister(0), &[], Repr::Tagged);
        let value = b.node(0, Kind::InitialRegister(1), &[], Repr::Tagged);
        let other = b.node(0, Kind::InitialRegister(2), &[], Repr::Tagged);
        let shape = b.node(0, Kind::LoadReceiverShape, &[object], Repr::Word);
        b.branch(0, shape, 1, 2);
        b.predecessors(1, &[0]);
        b.predecessors(2, &[0]);
        b.predecessors(3, &[1, 2]);
        let first = b.node(1, Kind::CheckNumber, &[value], Repr::None);
        b.node(1, field_store(7), &[object, value], Repr::None);
        if alias {
            b.node(1, field_store(7), &[other, object], Repr::None);
        }
        b.jump(1, 3);
        let double = b.graph.constant(Kind::ConstFloat64((-0.0f64).to_bits()));
        let boxed = b.node(2, Kind::Float64ToTagged, &[double], Repr::Tagged);
        b.node(2, field_store(7), &[object, boxed], Repr::None);
        b.jump(2, 3);
        let load = b.node(3, field_load(7), &[object], Repr::Tagged);
        let barrier = b.node(3, Kind::WriteBarrier, &[other, load], Repr::None);
        let check = b.node(3, Kind::CheckNumber, &[load], Repr::None);
        let exact = b.node(3, Kind::CheckedNumberToInt32, &[load], Repr::Int32);
        b.control(3, Kind::Return, &[load]);
        field_joins::forward_own_fields(&mut b.graph, &b.blocks, None);
        assert_eq!(b.body(3).contains(&load), alias);
        value_facts::remove_static_checks(&mut b.graph, &b.blocks);
        assert!(b.body(3).contains(&check));
        value_facts::specialize(&mut b.graph, &b.blocks);
        assert!(b.body(1).contains(&first));
        assert_eq!(b.body(3).contains(&barrier), alias);
        assert_eq!(b.body(3).contains(&check), alias);
        assert!(
            b.body(3).contains(&exact),
            "negative zero needs an exact conversion"
        );
    }
}

#[test]
fn type_test_only_proves_its_success_edge_even_when_negated() {
    use otter_bytecode::{TypeOfKind, TypeOfTest};
    for negate in [false, true] {
        let mut b = Builder::new(4);
        let x = b.node(0, Kind::InitialRegister(0), &[], Repr::Tagged);
        let test = TypeOfTest {
            kind: TypeOfKind::String,
            negate,
        }
        .encode();
        let flag = b.node(0, Kind::TestTypeOf { test }, &[x], Repr::Tagged);
        b.control(
            0,
            Kind::Branch {
                kind: BranchKind::Truthy,
                if_true: b.blocks[1],
                if_false: b.blocks[2],
            },
            &[flag],
        );
        b.predecessors(1, &[0]);
        b.predecessors(2, &[0]);
        b.predecessors(3, &[1, 2]);
        for arm in 1..=2 {
            b.node(arm, Kind::CheckString, &[x], Repr::None);
            b.jump(arm, 3);
        }
        b.control(3, Kind::Return, &[x]);
        crate::graph::value_facts::specialize(&mut b.graph, &b.blocks);
        assert_eq!(b.body(1).is_empty(), !negate);
        assert_eq!(b.body(2).is_empty(), negate);
    }
}

#[test]
fn hole_and_unchecked_entries_keep_their_checks_across_context_joins() {
    use crate::graph::{field_joins, value_facts};
    use otter_vm::value::tag;
    for (bits, needs_check) in [
        (tag::VALUE_HOLE, true),
        (tag::VALUE_UNDEFINED, false),
        (
            otter_vm::Value::number(otter_vm::NumberValue::Double(f64::NAN)).to_bits(),
            false,
        ),
    ] {
        let mut b = Builder::new(4);
        let context = b.node(0, Kind::InitialRegister(0), &[], Repr::Tagged);
        let shape = b.node(0, Kind::InitialRegister(1), &[], Repr::Word);
        b.branch(0, shape, 1, 2);
        b.predecessors(1, &[0]);
        b.predecessors(2, &[0]);
        b.predecessors(3, &[1, 2]);
        for (arm, value) in [(1, bits), (2, tag::VALUE_NULL)] {
            let value = b.graph.constant(Kind::ConstTagged(value));
            b.node(
                arm,
                Kind::StoreContextSlot(32),
                &[context, value],
                Repr::None,
            );
            b.jump(arm, 3);
        }
        let value = b.node(3, Kind::LoadContextSlot(32), &[context], Repr::Tagged);
        let check = b.node(3, Kind::CheckNotHole, &[value], Repr::None);
        let number = b.node(3, Kind::CheckNumber, &[value], Repr::None);
        b.control(3, Kind::Return, &[value]);
        field_joins::forward_context_slots(&mut b.graph, &b.blocks, None);
        assert!(!b.body(3).contains(&value));
        value_facts::remove_static_checks(&mut b.graph, &b.blocks);
        assert_eq!(b.body(3).contains(&check), needs_check);
        assert!(b.body(3).contains(&number));
    }
}

#[test]
fn forwarded_nan_and_negative_zero_fold_type_tests_without_changing_values() {
    use crate::graph::{field_joins, fold};
    use otter_bytecode::{TypeOfKind, TypeOfTest};
    use otter_vm::value::tag;
    let mut b = Builder::new(4);
    let object = b.node(0, Kind::InitialRegister(0), &[], Repr::Tagged);
    let shape = b.node(0, Kind::LoadReceiverShape, &[object], Repr::Word);
    b.branch(0, shape, 1, 2);
    b.predecessors(3, &[1, 2]);
    for (arm, number) in [(1, f64::NAN), (2, -0.0)] {
        b.predecessors(arm, &[0]);
        let raw = b.graph.constant(Kind::ConstFloat64(number.to_bits()));
        let tagged = b.node(arm, Kind::Float64ToTagged, &[raw], Repr::Tagged);
        b.node(arm, field_store(7), &[object, tagged], Repr::None);
        b.jump(arm, 3);
    }
    let loaded = b.node(3, field_load(7), &[object], Repr::Tagged);
    let test = TypeOfTest {
        kind: TypeOfKind::Number,
        negate: false,
    }
    .encode();
    let flag = b.node(3, Kind::TestTypeOf { test }, &[loaded], Repr::Tagged);
    let conversion = b.node(3, Kind::CheckedNumberToInt32, &[loaded], Repr::Int32);
    b.control(3, Kind::Return, &[flag]);
    field_joins::forward_own_fields(&mut b.graph, &b.blocks, None);
    fold::fold(&mut b.graph, &mut b.blocks, &mut vec![], |_, _| false);
    assert!(!b.body(3).contains(&flag));
    assert!(b.body(3).contains(&conversion));
    let ret = b.graph.block(b.blocks[3]).control.unwrap();
    assert_eq!(
        b.graph.node(b.graph.node(ret).inputs[0]).kind,
        Kind::ConstTagged(tag::VALUE_TRUE)
    );
}

#[test]
fn an_unproved_osr_operand_cannot_borrow_the_normal_entrys_type() {
    for prove_osr in [false, true] {
        let mut b = Builder::new(3);
        let normal = b.node(0, Kind::InitialRegister(0), &[], Repr::Tagged);
        let osr = b.node(1, Kind::InitialRegister(0), &[], Repr::Tagged);
        b.node(0, Kind::CheckString, &[normal], Repr::None);
        if prove_osr {
            b.node(1, Kind::CheckString, &[osr], Repr::None);
        }
        b.jump(0, 2);
        b.jump(1, 2);
        b.predecessors(2, &[0, 1]);
        let phi = b.graph.add_node(Kind::Phi, &[normal, osr], Repr::Tagged);
        b.graph.node_mut(phi).block = Some(b.blocks[2]);
        b.graph.block_mut(b.blocks[2]).phis.push(phi);
        let check = b.node(2, Kind::CheckString, &[phi], Repr::None);
        let barrier = b.node(2, Kind::WriteBarrier, &[phi, phi], Repr::None);
        b.control(2, Kind::Return, &[phi]);
        crate::graph::value_facts::specialize(&mut b.graph, &b.blocks);
        assert_eq!(b.body(2).contains(&check), !prove_osr);
        assert!(b.body(2).contains(&barrier));
    }
}
