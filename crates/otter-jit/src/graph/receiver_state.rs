//! Transactional snapshots of virtual receivers at eager exits.
//!
//! # Contents
//! - [State] holds the current scalar fields by allocation identity.
//! - [Snapshot] closes the live frame roots over nested receiver fields and
//!   existing virtual recipes, including aliases introduced by forwarded loads.
//! - [Snapshot::publish] copies the inline chain only after the walk succeeds.
//!
//! # Invariants
//! - Each identity has one recipe per exit, shared across inline frames.
//!   Separate allocations with equal fields remain distinct.
//! - Recipe inputs are physical values or earlier recipes. A missing live
//!   object, cycle or exhausted work budget fails the speculative walk.
//! - Only unplaced nodes may be built speculatively. A retry discards them
//!   together with speculative phis and conversions.
//!
//! # See also
//! - [super::escape] owns control-flow joins and the commit point.
//! - [super::frame] lowers shared recipes to dense deoptimization identities.

use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::ir::{FrameStateId, Graph, Kind, NodeId, Repr};

/// Mutable field contents at one program point, separate from the identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Object {
    pub(super) shape: u32,
    pub(super) fields: SmallVec<[NodeId; 8]>,
}

pub(super) type State = FxHashMap<NodeId, Object>;

/// Every substitution is flattened when the load is first folded.
pub(super) fn resolve(replace: &FxHashMap<NodeId, NodeId>, value: NodeId) -> NodeId {
    replace.get(&value).copied().unwrap_or(value)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Missing(NodeId),
    Cycle,
    Budget,
}

const MAX_DEPTH: usize = 64;
pub(super) const MAX_SNAPSHOT_WORK: usize = 32_768;

/// Keys are allocation identities or existing recipe ids, never field values.
/// A pending entry is on the current DFS path.
#[derive(Default, Debug)]
pub(super) struct Snapshot {
    recipes: FxHashMap<NodeId, Option<NodeId>>,
}

struct Capture<'a> {
    graph: &'a mut Graph,
    state: &'a State,
    live: &'a FxHashSet<NodeId>,
    replace: &'a FxHashMap<NodeId, NodeId>,
    remaining: &'a mut usize,
}

impl Snapshot {
    pub(super) fn capture(
        graph: &mut Graph,
        eager: FrameStateId,
        state: &State,
        live: &FxHashSet<NodeId>,
        replace: &FxHashMap<NodeId, NodeId>,
        remaining: &mut usize,
    ) -> Result<Option<Self>, Failure> {
        let mut roots = SmallVec::<[NodeId; 4]>::new();
        for frame in graph.state_chain(eager) {
            for value in graph.frame_state(frame).values() {
                let root = resolve(replace, value);
                if live.contains(&root) || graph.node(root).kind.is_virtual_recipe() {
                    roots.push(root);
                }
            }
        }
        if roots.is_empty() {
            return Ok(None);
        }
        let mut capture = Capture {
            graph,
            state,
            live,
            replace,
            remaining,
        };
        let mut snapshot = Self::default();
        let mut changed = false;
        for root in roots {
            changed |= snapshot.expand(&mut capture, root, 0)? != root;
        }
        Ok(changed.then_some(snapshot))
    }

    fn expand(
        &mut self,
        cx: &mut Capture<'_>,
        id: NodeId,
        depth: usize,
    ) -> Result<NodeId, Failure> {
        if let Some(&known) = self.recipes.get(&id) {
            return known.ok_or(Failure::Cycle);
        }
        let receiver = cx.live.contains(&id);
        if !receiver && !cx.graph.node(id).kind.is_virtual_recipe() {
            return Ok(id);
        }
        if depth == MAX_DEPTH {
            return Err(Failure::Budget);
        }
        let (kind, mut fields) = if receiver {
            let object = cx.state.get(&id).ok_or(Failure::Missing(id))?;
            (
                Kind::Virtual(otter_vm::deopt::VirtualObjectKind::Shaped {
                    shape: object.shape,
                }),
                object.fields.clone(),
            )
        } else {
            let recipe = cx.graph.node(id);
            (recipe.kind.clone(), SmallVec::from_slice(&recipe.inputs))
        };
        *cx.remaining = cx
            .remaining
            .checked_sub(1 + fields.len())
            .ok_or(Failure::Budget)?;
        self.recipes.insert(id, None);
        let mut changed = receiver;
        for field in &mut fields {
            let input = resolve(cx.replace, *field);
            let next = self.expand(cx, input, depth + 1)?;
            changed |= next != *field;
            *field = next;
        }
        let recipe = if changed {
            cx.graph.add_node(kind, &fields, Repr::Tagged)
        } else {
            id
        };
        self.recipes.insert(id, Some(recipe));
        Ok(recipe)
    }

    pub(super) fn publish(
        self,
        graph: &mut Graph,
        node: NodeId,
        replace: &FxHashMap<NodeId, NodeId>,
    ) {
        let eager = graph
            .node(node)
            .eager
            .expect("snapshot owns an eager chain");
        let mut outer = None;
        for original in graph.state_chain(eager) {
            let mut frame = graph.frame_state(original).clone();
            if let Some(caller) = &mut frame.caller {
                caller.state = outer.expect("caller already copied");
            }
            frame.for_each_value_mut(|value| {
                let canonical = resolve(replace, *value);
                *value = self
                    .recipes
                    .get(&canonical)
                    .map(|slot| slot.expect("only complete snapshots are published"))
                    .unwrap_or(canonical);
            });
            outer = Some(graph.add_frame_state(frame));
        }
        graph.node_mut(node).eager = outer;
    }
}
