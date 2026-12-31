//! Immutable value types for SSA definitions and the paths to their uses.
//!
//! # Contents
//! - [Types] classifies successful results independently of register encoding.
//! - [Evidence] limits a refinement to a successful operation or branch edge.
//! - [Facts] solves tagged phis using each operand's own incoming edge.
//! - [remove_static_checks] uses unconditional proofs before code motion.
//! - [specialize] consumes path proofs after motion and field forwarding.
//!
//! # Invariants
//! Facts name SSA definitions, never addresses, shapes or mutable slots. A
//! clobber invalidates forwarding in the memory passes. A reload then has
//! its own identity, while a previously read value keeps its type across GC.
//! A Number includes NaN and negative zero. No number proof permits integer
//! conversion, bit equality or tag selection. The TDZ hole is not undefined.
//! No branch or later guard can justify its own inputs. All incoming edges,
//! including OSR, participate in a merge. Unknown cycles start unconstrained.
//!
//! # See also
//! - [super::field_joins] and [super::redundancy] replace heap reads.
//! - [super::write_barriers] recognizes physical immediate words.

use super::dominators::Dominators;
use super::ir::{BlockId, BranchKind, Graph, Kind, NodeId, Repr, StringIndexGuard};
use otter_bytecode::{TypeOfKind, TypeOfTest};
use otter_vm::{object::field_type, value::tag};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

/// Possible categories of a successful value. An unknown alternative must
/// retain a barrier. Even a non-nullish cell may move during collection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Types(u16);

impl Types {
    const ANY: Self = Self(u16::MAX);
    const NUMBER: Self = Self(1);
    const STRING: Self = Self(2);
    const BOOLEAN: Self = Self(4);
    const NULL: Self = Self(8);
    const UNDEFINED: Self = Self(16);
    const HOLE: Self = Self(32);
    const OBJECT: Self = Self(64);
    const BIGINT: Self = Self(128);
    const NULLISH: Self = Self(Self::NULL.0 | Self::UNDEFINED.0);
    const IMMEDIATE: Self = Self(Self::NUMBER.0 | Self::BOOLEAN.0 | Self::NULLISH.0);
    const INITIALIZED: Self = Self(!Self::HOLE.0);

    fn subset(self, allowed: Self) -> bool {
        self.0 != 0 && self.0 & !allowed.0 == 0
    }

    fn producer(graph: &Graph, id: NodeId) -> Self {
        let node = graph.node(id);
        match node.repr {
            Repr::Int32 | Repr::Float64 => return Self::NUMBER,
            Repr::None | Repr::Word => return Self::ANY,
            Repr::Tagged => {}
        }
        match node.kind {
            Kind::ConstTagged(tag::VALUE_NULL) => Self::NULL,
            Kind::ConstTagged(tag::VALUE_UNDEFINED) => Self::UNDEFINED,
            Kind::ConstTagged(tag::VALUE_HOLE) => Self::HOLE,
            Kind::ConstTagged(tag::VALUE_TRUE | tag::VALUE_FALSE) => Self::BOOLEAN,
            Kind::ConstTagged(bits) if otter_vm::Value::from_immediate_bits(bits).is_number() => {
                Self::NUMBER
            }
            Kind::ConstTagged(_) => Self::INITIALIZED,
            Kind::Int32ToTagged | Kind::Float64ToTagged | Kind::TaggedInt32Bit { .. } => {
                Self::NUMBER
            }
            Kind::LoadLiteral {
                is_string: false, ..
            } => Self::BIGINT,
            Kind::NewArrayEmpty
            | Kind::NewArrayLiteral
            | Kind::NewArrayWithLength
            | Kind::NewRestArray(_)
            | Kind::NewObject
            | Kind::NewNullPrototypeObject
            | Kind::NewObjectLiteral { .. }
            | Kind::NewRegExp(_) => Self::OBJECT,
            ref kind if kind.produces_boolean() => Self::BOOLEAN,
            ref kind if super::string_values::produces_string(kind) => Self::STRING,
            _ => Self::ANY,
        }
    }

    fn typeof_kind(self) -> Option<TypeOfKind> {
        Some(match self {
            Self::NUMBER => TypeOfKind::Number,
            Self::BOOLEAN => TypeOfKind::Boolean,
            Self::UNDEFINED => TypeOfKind::Undefined,
            Self::STRING => TypeOfKind::String,
            Self::BIGINT => TypeOfKind::BigInt,
            types if types.subset(Self(Self::OBJECT.0 | Self::NULL.0)) => TypeOfKind::Object,
            _ => return None,
        })
    }

    /// Complete, effect-free checks. Other guards can imply a type without
    /// the reverse being true (an exact conversion also checks the value).
    fn requirement(kind: &Kind) -> Option<Self> {
        Some(match *kind {
            Kind::CheckString => Self::STRING,
            Kind::CheckNumber => Self::NUMBER,
            Kind::CheckBoolean => Self::BOOLEAN,
            Kind::CheckNotHole => Self::INITIALIZED,
            Kind::CheckNotNullish { mask } => {
                let mut allowed = Self::ANY;
                if u64::from(mask) & field_type::NULL != 0 {
                    allowed.0 &= !Self::NULL.0;
                }
                if u64::from(mask) & field_type::UNDEFINED != 0 {
                    allowed.0 &= !Self::UNDEFINED.0;
                }
                allowed
            }
            _ => return None,
        })
    }

    fn after(kind: &Kind) -> Option<Self> {
        match kind {
            Kind::CheckedNumberToInt32
            | Kind::CheckedTaggedToFloat64
            | Kind::CheckedTaggedToIndex => Some(Self::NUMBER),
            Kind::CheckKeyAtom(otter_vm::jit::JitKeyAtom::String(_))
            | Kind::LoadStringLength
            | Kind::StringCharCodeAt { .. }
            | Kind::LoadNamedProperty {
                memory: super::ir::NamedLoadMemory::StringPrototype(_),
                ..
            } => Some(Self::STRING),
            _ => Self::requirement(kind),
        }
    }
}

pub(super) fn initialized(graph: &Graph, value: NodeId) -> bool {
    Types::producer(graph, value).subset(Types::INITIALIZED)
}

#[derive(Clone, Copy)]
enum Evidence {
    After(BlockId, usize),
    Edge { from: BlockId, to: BlockId },
}

#[derive(Clone, Copy)]
struct Use {
    block: BlockId,
    position: usize,
    /// Only a phi reads a value on an edge, after taking the branch.
    successor: Option<BlockId>,
}

impl Evidence {
    fn reaches(self, graph: &Graph, dom: &Dominators, at: Use) -> bool {
        match self {
            Self::After(block, position) if block == at.block => position < at.position,
            Self::After(block, _) => dom.dominates(block, at.block),
            Self::Edge { from, to } => {
                (at.block == from && at.successor == Some(to))
                    || (graph.block(to).predecessors.as_slice() == [from]
                        && dom.dominates(to, at.block))
            }
        }
    }
}

#[derive(Default)]
struct Refinements(FxHashMap<NodeId, SmallVec<[(Evidence, Types); 2]>>);

impl Refinements {
    fn collect(graph: &Graph, layout: &[BlockId]) -> Self {
        let mut facts = Self::default();
        for &block in layout {
            let data = graph.block(block);
            for (position, &id) in data.body.iter().enumerate() {
                let node = graph.node(id);
                if let Some(types) = Types::after(&node.kind) {
                    let proofs = facts.0.entry(node.inputs[0]).or_default();
                    // The earliest proof in a block covers every subsequent
                    // identical observation, including character reads.
                    if !proofs.iter().rev().take_while(|(proof, _)| {
                        matches!(proof, Evidence::After(owner, _) if *owner == block)
                    }).any(|(_, previous)| *previous == types) {
                        proofs.push((Evidence::After(block, position), types));
                    }
                }
            }
            let Some(control) = data.control else {
                continue;
            };
            let branch = graph.node(control);
            let Kind::Branch {
                kind,
                if_true,
                if_false,
            } = branch.kind
            else {
                continue;
            };
            if if_true == if_false {
                continue;
            }
            let input = branch.inputs[0];
            let mut record = |value, to, types| {
                facts
                    .0
                    .entry(value)
                    .or_default()
                    .push((Evidence::Edge { from: block, to }, types));
            };
            match kind {
                BranchKind::Nullish => {
                    record(input, if_true, Types::NULLISH);
                    record(input, if_false, Types(!Types::NULLISH.0));
                }
                BranchKind::Truthy | BranchKind::BitSet(0) => {
                    let operation = graph.node(input);
                    let Kind::TestTypeOf { test } = operation.kind else {
                        continue;
                    };
                    let Some(test) = TypeOfTest::decode(test) else {
                        continue;
                    };
                    // typeof undefined includes host objects and typeof object
                    // includes null. Only refine exact primitive categories.
                    let types = match test.kind {
                        TypeOfKind::Number => Types::NUMBER,
                        TypeOfKind::String => Types::STRING,
                        TypeOfKind::Boolean => Types::BOOLEAN,
                        _ => continue,
                    };
                    record(
                        operation.inputs[0],
                        if test.negate { if_false } else { if_true },
                        types,
                    );
                }
                _ => {}
            }
        }
        facts
    }
}

/// Producer facts are valid wherever the SSA definition is available.
/// Refinements are queried at the original schedule, before removing checks.
pub(super) struct Facts {
    phis: Vec<Types>,
    guarded: Option<(Dominators, Refinements)>,
}

impl Facts {
    pub(super) fn unconditional(graph: &Graph, layout: &[BlockId]) -> Self {
        Self::solve(graph, layout, Refinements::default())
    }

    fn definition(&self, graph: &Graph, value: NodeId) -> Types {
        let node = graph.node(value);
        if node.kind == Kind::Phi && node.repr == Repr::Tagged {
            self.phis[value.0 as usize]
        } else {
            Types::producer(graph, value)
        }
    }

    /// Constant folding can create new constants while querying this
    /// snapshot. Only phis are cached and this pass cannot create new phis.
    pub(super) fn known_typeof(&self, graph: &Graph, value: NodeId) -> Option<TypeOfKind> {
        self.definition(graph, value).typeof_kind()
    }

    fn at(&self, graph: &Graph, value: NodeId, at: Use) -> Types {
        let mut result = self.definition(graph, value);
        if let Some((dom, facts)) = &self.guarded
            && let Some(proofs) = facts.0.get(&value)
        {
            for &(proof, types) in proofs {
                if proof.reaches(graph, dom, at) {
                    result.0 &= types.0;
                }
            }
        }
        result
    }

    fn solve(graph: &Graph, layout: &[BlockId], refinements: Refinements) -> Self {
        let mut facts = Self {
            phis: vec![Types::ANY; graph.nodes.len()],
            guarded: (!refinements.0.is_empty())
                .then(|| (Dominators::compute(graph, layout), refinements)),
        };
        // A phi only loses alternatives. Queue its users on change, including
        // loop backedges. No recursive walk or optimistic type for a cycle.
        let mut users = FxHashMap::<NodeId, SmallVec<[NodeId; 2]>>::default();
        let mut work = Vec::new();
        let mut queued = vec![false; graph.nodes.len()];
        for &block in layout {
            for &phi in &graph.block(block).phis {
                let node = graph.node(phi);
                if node.repr != Repr::Tagged || node.inputs.is_empty() {
                    continue;
                }
                for &input in &node.inputs {
                    if graph.node(input).kind == Kind::Phi {
                        users.entry(input).or_default().push(phi);
                    }
                }
                work.push(phi);
                queued[phi.0 as usize] = true;
            }
        }
        while let Some(phi) = work.pop() {
            let index = phi.0 as usize;
            queued[index] = false;
            let node = graph.node(phi);
            let block = node.block.expect("scheduled phi");
            let predecessors = &graph.block(block).predecessors;
            assert_eq!(predecessors.len(), node.inputs.len());
            let mut union = Types(0);
            for (&input, &pred) in node.inputs.iter().zip(predecessors) {
                union.0 |= facts
                    .at(
                        graph,
                        input,
                        Use {
                            block: pred,
                            position: usize::MAX,
                            successor: Some(block),
                        },
                    )
                    .0;
            }
            if facts.phis[index] == union {
                continue;
            }
            debug_assert_eq!(union.0 & !facts.phis[index].0, 0);
            facts.phis[index] = union;
            if let Some(dependents) = users.get(&phi) {
                for &user in dependents {
                    if !std::mem::replace(&mut queued[user.0 as usize], true) {
                        work.push(user);
                    }
                }
            }
        }
        facts
    }
}

/// Before motion use only definitions and unconditional phi bounds. Do not
/// remove a check based on a branch while its consumer can still move.
pub(super) fn remove_static_checks(graph: &mut Graph, layout: &[BlockId]) {
    let facts = Facts::unconditional(graph, layout);
    for &block in layout {
        let mut body = std::mem::take(&mut graph.block_mut(block).body);
        body.retain(|&id| {
            let data = graph.node(id);
            !Types::requirement(&data.kind)
                .is_some_and(|types| facts.definition(graph, data.inputs[0]).subset(types))
        });
        graph.block_mut(block).body = body;
    }
}

/// No heap layout, object identity, numeric encoding or element bounds are
/// inferred here. Insertion barriers can disappear only for immediate words.
pub(super) fn specialize(graph: &mut Graph, layout: &[BlockId]) {
    let facts = Facts::solve(graph, layout, Refinements::collect(graph, layout));
    for &block in layout {
        let mut body = std::mem::take(&mut graph.block_mut(block).body);
        let mut position = 0;
        body.retain(|&id| {
            let at = Use {
                block,
                position,
                successor: None,
            };
            position += 1;
            let node = graph.node(id);
            match node.kind {
                Kind::WriteBarrier => {
                    let value = node.inputs[1];
                    let immediate = super::write_barriers::is_immediate(graph, value)
                        || (graph.node(value).repr == Repr::Tagged
                            && facts.at(graph, value, at).subset(Types::IMMEDIATE));
                    !immediate
                }
                Kind::StringCharCodeAt { .. } => {
                    let string = facts.at(graph, node.inputs[0], at).subset(Types::STRING);
                    if let Kind::StringCharCodeAt { guard, .. } = &mut graph.node_mut(id).kind {
                        *guard = if string {
                            StringIndexGuard::Bounds
                        } else {
                            StringIndexGuard::TypeAndBounds
                        };
                    }
                    true
                }
                _ => !Types::requirement(&node.kind)
                    .is_some_and(|types| facts.at(graph, node.inputs[0], at).subset(types)),
            }
        });
        graph.block_mut(block).body = body;
    }
}
