//! Store programs for receivers whose exact shape compiled code proves.
//!
//! A megamorphic named store site carries no per-receiver programs: its
//! receivers are many, and the shared action table serves them. A receiver
//! compiled code knows exactly — the `this` its own construct entry
//! allocates, or one an inlined construct allocates — needs none of that:
//! what a store does to an object of one exact shape follows from the shape,
//! its interned transitions and the live prototype chain, as a monomorphic
//! site's program would record it.
//!
//! # Contents
//! - `bake_own_receiver_plan` names the receiver the body's own construct
//!   entry allocates, when one steady family fixes it.
//! - `bake_proved_stores_tree` discovers exact store atoms and receiver
//!   families across the source tree, including guarded method bodies.
//! - Each shape/atom recipe is prepared once and shared by the source views.
//!
//! # Invariants
//! - A program is exactly the one a monomorphic site would hold for that
//!   receiver shape: shape guard, chain proof (null link or validity cell),
//!   extensibility and geometry guards, then the store and the published
//!   child. Every shape and validity cell it names enters the compile roots.
//!   As for exported programs, a prototype-role shape, or a shape that
//!   cannot grow for an append, gets none.
//! - The directory keys programs by `(atom, shape)`. Each source uses its
//!   own byte PC to name the atom, and keeps its own field ownership records.
//! - Nothing here allocates on the GC heap or changes any shape or table.
//!
//! # See also
//! - [`crate::object::shape_store`] resolves one store.
//! - `crate::property_ic` builds the same programs from installed handlers.

use crate::heap_read::CurrentPayload as _;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};

use rustc_hash::{FxHashMap, FxHashSet};

use super::Baker;
use crate::constructor_layout::ConstructorFamilyOwner;
use crate::heap_read::HeapRead;
use crate::jit::{JitCacheIrOp, JitCacheIrProgram, JitCompileSnapshot};
use crate::object::{
    ShapeHandle, ShapeStore, StorePropertyTransitionKind, shape_body,
    shape_interner::ShapeInterner, shape_store,
};
use crate::property_atom::{AtomId, AtomizedPropertyKey, PropertyAtom};

/// Enough of one family to follow ordinary constructor field chains.
const MAX_SHAPES_PER_ROOT: usize = 24;
const MAX_PROVED_SHAPES: usize = 384;
/// Bound the product of discovered shapes and distinct source keys.
const MAX_KEY_PROBES: usize = 16384;

impl Baker<'_> {
    /// The receiver `fid`'s own construct entry allocates: the plan of its
    /// one finalized, attached base-constructor family whose new.target is a
    /// closure of `fid` itself, fitted with the family's empty root.
    pub(super) fn bake_own_receiver_plan(&mut self, view: &mut JitCompileSnapshot, fid: u32) {
        if view.derived_constructor {
            return;
        }
        let heap = &self.env.heap;
        let mut family = None;
        for layout in self
            .env
            .shared
            .constructor_families
            .try_of_owner(fid)
            .unwrap_or_default()
        {
            let admitted = heap.read_payload(layout, |body| {
                (body.owner() == (ConstructorFamilyOwner::Closure, fid)
                    && body.base_function_id() == fid
                    && body.finalized()
                    && !body.detached())
                .then(|| body.family_id())
            });
            match (admitted, family) {
                (None, _) => {}
                (Some(id), None) => family = Some(id),
                // Two families allocate differently: no single entry shape.
                (Some(_), Some(_)) => return,
            }
        }
        let Some((mut plan, _)) =
            family.and_then(|family| self.bake_receiver_allocation_plan(fid, family))
        else {
            return;
        };
        if plan.new_target_is_class {
            return;
        }
        // The entry's other receivers are the root's too: fit the root alone.
        plan.receiver_shape = 0;
        plan.initial_field_count = 0;
        view.own_receiver_plan = Some(plan);
    }

    /// Prepare one recipe directory for the original body and all its inline
    /// sources. Every site selects by its own live atom and proved shape.
    pub(super) fn bake_proved_stores_tree(
        &mut self,
        view: &mut JitCompileSnapshot,
        context: &crate::ExecutionContext,
    ) {
        let mut demands = BTreeMap::new();
        let mut roots = Vec::new();
        collect_demands(view, context, &mut demands, &mut roots);
        if demands.is_empty() {
            return;
        }
        let shape_budget = MAX_PROVED_SHAPES.min(MAX_KEY_PROBES / demands.len());
        let shapes = self.descendant_shapes(&roots, shape_budget);
        let mut programs = FxHashMap::<u32, FxHashMap<u32, JitCacheIrProgram>>::default();
        for shape in shapes {
            for (&atom, name) in &demands {
                let key =
                    AtomizedPropertyKey::new(PropertyAtom::new(AtomId::from_global(atom)), name);
                if let Some((token, program)) = self.proved_store_program(shape, key) {
                    programs.entry(atom).or_default().insert(token, program);
                }
            }
        }
        if !programs.is_empty() {
            install_programs(view, &Arc::new(programs));
        }
    }

    /// The program of a store of `key` into an object of exactly `shape`.
    fn proved_store_program(
        &mut self,
        shape: ShapeHandle,
        key: AtomizedPropertyKey<'_>,
    ) -> Option<(u32, JitCacheIrProgram)> {
        let store = shape_store(&self.env.heap, shape, key)?;
        // As an exported program: never into a prototype, never an append to
        // an object that cannot grow.
        let state = crate::object::shape_body::state_of(shape);
        if state.is_prototype()
            || (matches!(store, ShapeStore::Append { .. }) && !state.is_extensible())
        {
            return None;
        }
        let token = self.bake_shape(shape)?;
        let atom = key.atom().id().raw();
        let ops = match store {
            ShapeStore::Own(field) => vec![
                JitCacheIrOp::GuardShape {
                    object: 0,
                    shape: token,
                },
                JitCacheIrOp::GuardAtomSlot {
                    object: 0,
                    atom,
                    field,
                    writable: true,
                },
                JitCacheIrOp::StoreField { object: 0, field },
            ],
            ShapeStore::Append { child, field, kind } => {
                let child = self.bake_shape(child)?;
                let chain = match kind {
                    StorePropertyTransitionKind::OwnAdd => {
                        JitCacheIrOp::GuardPrototypeNull { object: 0 }
                    }
                    StorePropertyTransitionKind::PrototypeChainMissing { validity }
                    | StorePropertyTransitionKind::PrototypeWritableData { validity } => {
                        JitCacheIrOp::GuardPrototypeValidity {
                            validity: self.bake_prototype_validity(&validity)?,
                        }
                    }
                };
                vec![
                    JitCacheIrOp::GuardShape {
                        object: 0,
                        shape: token,
                    },
                    chain,
                    JitCacheIrOp::GuardExtensible { object: 0, field },
                    JitCacheIrOp::StoreField { object: 0, field },
                    JitCacheIrOp::PublishShape {
                        object: 0,
                        shape: child,
                    },
                ]
            }
        };
        Some((
            token,
            JitCacheIrProgram {
                ops: ops.into_boxed_slice(),
            },
        ))
    }

    /// Admit a bounded prefix of each receiver family. Process one shape per
    /// family per round so a wide family can't spend the entire budget.
    fn descendant_shapes(&self, roots: &[u32], budget: usize) -> Vec<ShapeHandle> {
        let unique: BTreeSet<_> = roots.iter().copied().filter(|&token| token != 0).collect();
        let mut seen = FxHashSet::default();
        let mut queues: Vec<_> = unique
            .into_iter()
            .map(|token| {
                // SAFETY: the session's baker already rooted this shape token.
                VecDeque::from([unsafe { ShapeHandle::from_offset(token) }])
            })
            .collect();
        let mut result = Vec::new();
        for _ in 0..MAX_SHAPES_PER_ROOT {
            for queue in &mut queues {
                while let Some(shape) = queue.pop_front() {
                    if !seen.insert(shape) {
                        continue;
                    }
                    if result.len() == budget {
                        return result;
                    }
                    result.push(shape);
                    queue.extend(ShapeInterner::children_of(&self.env.heap, shape));
                    break;
                }
            }
        }
        result
    }
}

type Programs = Arc<FxHashMap<u32, FxHashMap<u32, JitCacheIrProgram>>>;

fn collect_demands(
    view: &JitCompileSnapshot,
    context: &crate::ExecutionContext,
    names: &mut BTreeMap<u32, String>,
    roots: &mut Vec<u32>,
) {
    if let Some(plan) = view.own_receiver_plan {
        roots.push(plan.prototype_root);
    }
    for callee in view.direct_constructs.values() {
        if let Some(plan) = callee.receiver_allocation {
            roots.extend([plan.prototype_root, plan.receiver_shape]);
        }
    }
    if let Ok(owner) = context.for_function(view.code_block.id) {
        for (instruction, site) in view.shared_named_store_sites() {
            if names.contains_key(&site.atom) {
                continue;
            }
            if let Some(key) = instruction
                .const_index(&view.code_block, 1)
                .and_then(|index| owner.property_atom_for_function(view.code_block.id, index))
                .filter(|key| key.atom().id().raw() == site.atom)
            {
                names.insert(site.atom, key.name().to_owned());
            }
        }
    }
    for callee in view.inline_callees.values() {
        collect_demands(&callee.body, context, names, roots);
    }
    for methods in view.method_targets.values() {
        for method in methods {
            if let Some(body) = &method.body {
                collect_demands(body, context, names, roots);
            }
        }
    }
}

fn install_programs(view: &mut JitCompileSnapshot, programs: &Programs) {
    if view
        .shared_named_store_sites()
        .any(|(_, site)| programs.contains_key(&site.atom))
    {
        view.proved_store_programs = programs.clone();
    }
    for callee in view.inline_callees.values_mut() {
        install_programs(Arc::make_mut(&mut callee.body), programs);
    }
    for methods in view.method_targets.values_mut() {
        for method in methods {
            if let Some(body) = &mut method.body {
                install_programs(Arc::make_mut(body), programs);
            }
        }
    }
}
