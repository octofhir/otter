//! Materialize a scalar receiver on the path returning its identity.
//!
//! # Contents
//! - [ReturnSite::plan] proves the terminal use and exact in-object layout.
//! - [ReturnSite::publish] binds fields and the pre-return recovery recipe.
//!
//! # Invariants
//! - The constructor guard stays at its original source. Only a terminal
//!   branch can allocate later, at most once per source execution.
//! - A return has one live register and no successor. Synthetic returns
//!   following a tail call cannot reconstruct this way.
//! - Nested receiver fields must close over a bounded, acyclic set of
//!   exact allocations. No caller or shape transition is inferred. A failed
//!   proof leaves the original allocation and stores in place.
//! - The native fit and its exit recipe use exactly the same tagged inputs.
//!
//! # See also
//! - [super::escape] commits all plans after the speculative walk succeeds.
//! - [super::frame] lowers the virtual fallback and collector-visible homes.

#![forbid(unsafe_code)]

use otter_bytecode::{Op, Operand};
use otter_vm::JitCompileSnapshot;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::ir::{BlockId, FrameState, Graph, Kind, NodeId, Repr};
use super::receiver_admission::Cause;
use super::receiver_group::{Field, Group, MAX_BYTES, MAX_FIELDS, MAX_MEMBERS, Member};
use super::receiver_state::{State, resolve};

/// Inline entries, continuations and split edges may introduce jumps on
/// either side of the branch. Prove that the terminal path is conditional
/// before block coalescing, stopping at joins and loop headers.
fn conditional_path(graph: &Graph, source: BlockId, mut block: BlockId) -> bool {
    for _ in 0..32 {
        if block == source || graph.block(block).is_loop {
            return false;
        }
        let &[pred] = graph.block(block).predecessors.as_slice() else {
            return false;
        };
        let Some(control) = graph.block(pred).control else {
            return false;
        };
        match graph.node(control).kind {
            Kind::Branch {
                if_true, if_false, ..
            } => return if_true != if_false,
            Kind::Jump(_) => block = pred,
            _ => return false,
        }
    }
    false
}

pub(super) struct ReturnSite {
    pub(super) receivers: SmallVec<[NodeId; MAX_MEMBERS]>,
    pub(super) at: NodeId,
    register: u16,
    group: Group,
    inputs: SmallVec<[NodeId; 8]>,
}

struct Planner<'a> {
    graph: &'a Graph,
    view: &'a JitCompileSnapshot,
    state: &'a State,
    live: &'a FxHashSet<NodeId>,
    replace: &'a FxHashMap<NodeId, NodeId>,
    remaining: &'a mut usize,
    ids: FxHashMap<NodeId, Option<usize>>,
    field_count: usize,
    site: ReturnSite,
}

impl Planner<'_> {
    /// A pending id detects cycles. Each new id consumes a member before
    /// recursion, bounding stack depth even for pathological source chains.
    fn member(&mut self, receiver: NodeId) -> Result<usize, Cause> {
        if let Some(index) = self.ids.get(&receiver) {
            return index.ok_or(Cause::CyclicStorage);
        }
        let at = self.site.at;
        let limit = Cause::ReturnGroupLimit(at);
        if self.ids.len() == MAX_MEMBERS
            || (!self.ids.is_empty() && !self.view.literal_allocations.group_allowed)
        {
            return Err(limit);
        }
        let Kind::NewReceiver(layout) = self.graph.node(receiver).kind else {
            return Err(Cause::ReturnUse(at));
        };
        let object = self
            .state
            .get(&receiver)
            .ok_or(Cause::MissingReceiver(at))?;
        if object.shape != layout.receiver_shape
            || object.fields.len() != usize::from(layout.initial_field_count)
            || layout.initial_field_count > layout.inline_capacity
        {
            return Err(Cause::ShapeMismatch(at));
        }
        self.field_count += object.fields.len();
        if self.field_count > MAX_FIELDS {
            return Err(limit);
        }
        *self.remaining = self
            .remaining
            .checked_sub(1 + object.fields.len())
            .ok_or(Cause::SnapshotBudget(at))?;
        self.ids.insert(receiver, None);
        let mut fields = Vec::with_capacity(object.fields.len());
        for &id in &object.fields {
            let value = resolve(self.replace, id);
            if self.live.contains(&value) {
                fields.push(Field::Child(self.member(value)?));
            } else {
                let field = self.graph.node(value);
                if field.kind.is_virtual_recipe()
                    || !matches!(field.repr, Repr::Tagged | Repr::Int32 | Repr::Float64)
                {
                    return Err(Cause::ReturnUse(at));
                }
                fields.push(Field::Input(self.site.inputs.len()));
                self.site.inputs.push(value);
            }
        }
        let group = &mut self.site.group;
        let byte = group.bytes;
        let size = self
            .view
            .field_layout
            .cell_bytes(usize::from(layout.inline_capacity));
        group.bytes = byte
            .checked_add(u32::try_from(size).map_err(|_| limit)?)
            .filter(|&total| total <= MAX_BYTES)
            .ok_or(limit)?;
        let index = group.members.len();
        group.members.push(Member {
            byte,
            layout,
            fields: fields.into_boxed_slice(),
        });
        self.ids.insert(receiver, Some(index));
        self.site.receivers.push(receiver);
        Ok(index)
    }
}

impl ReturnSite {
    pub(super) fn plan(
        graph: &Graph,
        view: &JitCompileSnapshot,
        at: NodeId,
        state: &State,
        live: &FxHashSet<NodeId>,
        replace: &FxHashMap<NodeId, NodeId>,
        remaining: &mut usize,
    ) -> Result<Self, Cause> {
        let terminal = graph.node(at);
        let receiver = terminal.inputs[0];
        let definition = graph.node(receiver);
        let reject = Cause::ReturnUse(at);
        let source = definition.block.ok_or(reject)?;
        if terminal.origin != 0 || !conditional_path(graph, source, terminal.block.ok_or(reject)?) {
            return Err(reject);
        }
        let code = &view.code_block;
        let instruction = view.instructions.get(terminal.pc as usize).ok_or(reject)?;
        if instruction.op(code) != Op::Return {
            return Err(reject);
        }
        let Some(Operand::Register(register)) = instruction.operand(code, 0) else {
            return Err(reject);
        };
        let mut planner = Planner {
            graph,
            view,
            state,
            live,
            replace,
            remaining,
            ids: FxHashMap::default(),
            field_count: 0,
            site: Self {
                receivers: SmallVec::new(),
                at,
                register,
                group: Group::default(),
                inputs: SmallVec::new(),
            },
        };
        planner.member(receiver)?;
        planner.site.group.inputs = planner.site.inputs.len();
        Ok(planner.site)
    }

    pub(super) fn publish(mut self, graph: &mut Graph, view: &JitCompileSnapshot) {
        let node = graph.node(self.at);
        let block = node.block.expect("placed return");
        let pc = node.pc;
        let add = |graph: &mut Graph, kind, inputs: &[NodeId]| {
            let id = graph.add_node(kind, inputs, Repr::Tagged);
            let data = graph.node_mut(id);
            data.pc = pc;
            data.origin = 0;
            id
        };
        for value in &mut self.inputs {
            let conversion = match graph.node(*value).repr {
                Repr::Tagged => continue,
                Repr::Int32 => Kind::Int32ToTagged,
                Repr::Float64 => Kind::Float64ToTagged,
                _ => unreachable!("admitted field"),
            };
            *value = add(graph, conversion, &[*value]);
            graph.node_mut(*value).block = Some(block);
            graph.block_mut(block).body.push(*value);
        }
        let recipe = self.group.recipe(graph, pc, &self.inputs);
        let index = graph.receiver_groups.len() as u32;
        graph.receiver_groups.push(self.group);
        let state = graph.add_frame_state(FrameState {
            pc,
            byte_pc: view.instructions[pc as usize].byte_pc,
            function_id: view.code_block.id,
            register_count: view.code_block.register_count,
            registers: vec![(self.register, recipe)],
            caller: None,
        });
        let object = add(graph, Kind::MaterializeReceiver(index), &self.inputs);
        graph.node_mut(object).block = Some(block);
        graph.node_mut(object).eager = Some(state);
        graph.block_mut(block).body.push(object);
        graph.node_mut(self.at).inputs[0] = object;
    }
}
