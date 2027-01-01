//! Family-owned bytecode constructor receiver preparation.
//!
//! # Contents
//! - Direct family admission or one observable prototype lookup.
//! - A single collecting allocator and immediate frame publication.
//! - A single prototype walk binds verified fields to the receiver family.
//!   An unproved or provisional family runs the original body.
//! - Finalized families select the same prepared stores as interpreter entry.
//! - Seven-completion provisional and future finalized family roots.
//!
//! # Invariants
//! On a direct hit the entered frame roots the actual owner. On a miss,
//! ConstructorRoots also protects operands through the observable lookup.
//! The complete receiver and exact ticket pass directly to the canonical
//! frame without an intervening safepoint. Completion uses that frame. Provisional
//! roots are never baked into receiver plans. Final roots affect only
//! future cells; all allocated cells keep their original physical capacity.
//!
//! # See also
//! - crate::constructor_layout owns family state and terminal sampling.
//! - crate::interp::host_call publishes canonical frame receiver/ticket fields.

use super::*;
use crate::constructor_layout::{ConstructorLayout, PreparedFamily};
use crate::gc_trace::RootCell;
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::native_abi::CommittedValueError;
use crate::object::ShapeHandle;
use otter_bytecode::constructor::ConstructorSource;

/// Compact metadata owned by the heap through a collecting prototype
/// lookup. The active caller already publishes the actual argument window.
struct ConstructorRoots {
    callee: RootCell<Value>,
    new_target: RootCell<Value>,
    prototype: RootCell<Value>,
    layout: RootCell<ConstructorLayout>,
}

impl ConstructorRoots {
    fn new(callee: Value, new_target: Value) -> Self {
        Self {
            callee: RootCell::new(callee),
            new_target: RootCell::new(new_target),
            prototype: RootCell::default(),
            layout: RootCell::new(ConstructorLayout::null()),
        }
    }
}

impl otter_gc::ExtraRootSource for ConstructorRoots {
    fn trace_extra_roots(&self, trace: &mut otter_gc::RootTrace<'_>) {
        self.callee.trace_extra(trace);
        self.new_target.trace_extra(trace);
        self.prototype.trace_extra(trace);
        self.layout.trace_extra(trace);
    }
}

/// A completed, unpublished allocation. The entered host turn consumes it
/// immediately, with no allocation or reentry between return and publication.
#[must_use]
pub(crate) struct AllocatedReceiver {
    value: Value,
    layout: ConstructorLayout,
}

impl AllocatedReceiver {
    /// The original receiver survives replacement of the mutable this binding.
    pub(crate) fn publish(self, frame: &mut crate::native_abi::Frame) -> Value {
        debug_assert!(frame.is_construct() && frame.construct_layout.get().is_null());
        frame.construct_layout.set(self.layout);
        frame.construct_receiver.set(self.value);
        frame.set_this_value(self.value);
        self.value
    }
}

impl Interpreter {
    /// Select and prepare a family after a direct admission miss.
    /// The first seven receivers reserve 64 persistent words on an unbakeable
    /// family lineage. Future receivers use only the published final root;
    /// source-proven fields and canonical overflow growth use that same root.
    fn prepare_receiver_family(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        roots: &ConstructorRoots,
    ) -> Result<AllocatedReceiver, VmError> {
        // The receiver is created on its prototype's lineage
        // (OrdinaryCreateFromConstructor); family preparation is rooted and may collect.
        let layout = self.constructor_layout_for_receiver(
            function_id,
            roots.new_target.get(),
            roots.prototype.get(),
            |vm, target| vm.constructor_field_bound(context, function_id, target),
        )?;
        let root = if layout.is_null() {
            // Legacy host objects with internal [[Construct]] have no current
            // constructor owner sidecar. Canonical allocation remains correct;
            // no finalized generated receiver plan is published for them.
            let bound = self.constructor_field_bound(context, function_id, roots.new_target.get());
            self.value_root(
                roots.prototype.get(),
                crate::object::receiver_inline_capacity(bound),
                crate::object::ShapeState::ORDINARY,
            )?
        } else {
            self.gc_heap.read_payload(
                layout,
                crate::constructor_layout::ConstructorLayoutBody::root,
            )
        };
        roots.layout.set(layout);
        let reserved_field_count =
            self.prepare_constructor_field_transitions(context, function_id, root, roots)?;
        let simple_shape =
            self.constructor_plans()
                .prepared_shape(function_id, root, reserved_field_count);
        self.allocate_receiver(roots.layout.get(), root, simple_shape, reserved_field_count)
    }

    fn allocate_receiver(
        &mut self,
        layout: ConstructorLayout,
        root: ShapeHandle,
        prepared: Option<ShapeHandle>,
        reserved: usize,
    ) -> Result<AllocatedReceiver, VmError> {
        let value = Value::object(crate::object::alloc_constructor_receiver(
            &mut self.gc_heap,
            root,
            prepared,
            reserved,
        )?);
        self.jit_runtime_stats.receiver_alloc_canonical += 1;
        Ok(AllocatedReceiver { value, layout })
    }

    /// The sole post-publication source-feedback owner, shared by canonical
    /// allocation and the generated actual-family fit. No allocation/reentry
    /// occurs; malformed completed state is an internal failure, never a Miss.
    /// The optional admitted source is borrowed; caller ownership is resolved
    /// only when recording an actual source allocation requires it.
    pub(crate) fn note_published_constructor_receiver(
        &self,
        context: Option<&ExecutionContext>,
        frame: &crate::native_abi::Frame,
        receiver: Value,
    ) -> Result<(), VmError> {
        if !frame.is_construct()
            || frame.construct_receiver.get() != receiver
            || receiver.as_object().is_none()
        {
            return Err(VmError::InvalidOperand);
        }
        if !frame.construct_layout.get().is_null()
            && self
                .gc_heap
                .read_payload(frame.construct_layout.get(), |body| {
                    body.base_function_id() != frame.header.function_id
                })
        {
            return Err(VmError::InvalidOperand);
        }
        // SELF/caller/ticket are already traced. Scalar feedback is written
        // only after complete receiver publication and retains no GC value.
        // Optimized code has consumed its sites' feedback; a deopt resumes
        // collection in the lower tier that reads it.
        // SAFETY: the entered child keeps its suspended caller chain
        // published throughout this noncollecting observation.
        if self.jit_hook.is_some()
            && let Some(caller) = unsafe { frame.caller_frame().as_ref() }
            && caller.header.kind != crate::native_abi::NativeFrameKind::Optimizing
        {
            self.record_prepared_construct_family(context, caller, frame)?;
        }
        self.release_sampled_construct_ticket(frame);
        Ok(())
    }

    /// Upper bound of static own stores before choosing the receiver's layout root.
    /// Dynamic field slack is measured only at terminal construction completion.
    fn constructor_field_bound(
        &mut self,
        context: &ExecutionContext,
        base: u32,
        target: Value,
    ) -> usize {
        let mut functions = smallvec::SmallVec::<[u32; 4]>::new();
        functions.push(base);
        let mut current = target;
        let mut visited = smallvec::SmallVec::<[Value; 4]>::new();
        loop {
            if visited.contains(&current) {
                break;
            }
            visited.push(current);
            let (callable, next) = if let Some(class) = current.as_class_constructor() {
                (
                    class.ctor(&self.gc_heap),
                    Some(class.ctor_proto(&self.gc_heap)),
                )
            } else {
                (current, None)
            };
            if let Some(fid) = callable.as_function().or_else(|| {
                callable
                    .as_closure(&self.gc_heap)
                    .map(|closure| closure.function_id())
            }) && !functions.contains(&fid)
            {
                functions.push(fid);
            }
            let Some(next) = next else {
                break;
            };
            if !next.as_class_constructor().is_some() {
                break;
            }
            current = next;
        }
        functions
            .into_iter()
            .map(|fid| self.constructor_field_count(context, fid))
            .sum()
    }

    /// An unlinked lazy placeholder contributes no fields.
    fn constructor_field_count(&self, context: &ExecutionContext, function_id: u32) -> usize {
        let Ok(entry) = self.entry_function(Some(context), function_id) else {
            return 0;
        };
        entry
            .body()
            .ok()
            .flatten()
            .map_or(0, |f| f.constructor.names().len())
    }

    /// OrdinaryCreateFromConstructor for an entered base constructor.
    /// A direct slot and prepared family need only the frame's live new.target.
    /// Resolve the callee code owner and register temporary roots only for
    /// preparation that can run a getter, create a prototype or change a family.
    pub(crate) fn prepare_base_construct_receiver(
        &mut self,
        stack: &mut ActivationStack,
        admitted: Option<&ExecutionContext>,
        function_id: u32,
        callee: Value,
        new_target: Value,
    ) -> Result<AllocatedReceiver, CommittedValueError> {
        self.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        self.jit_runtime_stats.runtime_constructs =
            self.jit_runtime_stats.runtime_constructs.saturating_add(1);
        if let Some(family) = PreparedFamily::lookup(&self.gc_heap, new_target, function_id) {
            let prepared =
                self.constructor_plans()
                    .prepared_shape(function_id, family.root, family.reserved);
            return self
                .allocate_receiver(family.layout, family.root, prepared, family.reserved)
                .map_err(CommittedValueError::JavaScript);
        }
        let owner = self
            .entry_owner(admitted, function_id)
            .map_err(CommittedValueError::Fatal)?;
        let roots = ConstructorRoots::new(callee, new_target);
        otter_gc::GcHeap::with_owned_roots(
            self,
            |vm| &mut vm.gc_heap,
            roots,
            |vm, roots| {
                let proto = match vm.construct_prototype_for_callee(
                    stack,
                    &owner,
                    &roots.new_target.get(),
                )? {
                    Some(prototype) => prototype,
                    None => vm
                        .constructor_prototype_value("Object")
                        .map_err(CommittedValueError::Fatal)?,
                };
                roots.prototype.set(proto);
                vm.prepare_receiver_family(&owner, function_id, roots)
                    .map_err(CommittedValueError::JavaScript)
            },
        )
    }

    /// Prepare the source-proven base-to-derived class shape chain without
    /// an observable `prototype` lookup. Materialized construct callers may
    /// prepare eligible finalized receiver metadata before canonical allocation;
    /// this observation itself never reserves an out-of-line receiver slab.
    /// [`Self::observe_class_constructor_field_transitions`] may allocate
    /// shapes, so the caller's callee, `new.target` and arguments ride the
    /// traced anchor stack and are written back relocated. Actual stores keep
    /// their source timing through executable property feedback or canonical
    /// completion.
    pub(crate) fn observe_class_constructor_field_transitions_rooted(
        &mut self,
        context: &ExecutionContext,
        callee: &mut Value,
        new_target: &mut Value,
        args: &mut [Value],
    ) -> Result<(), VmError> {
        let anchor = self.push_iteration_anchor(*callee) - 1;
        self.push_iteration_anchor(*new_target);
        for &arg in args.iter() {
            self.push_iteration_anchor(arg);
        }
        let observed = self.observe_class_constructor_field_transitions(context, *new_target);
        *callee = self.iteration_anchor(anchor);
        *new_target = self.iteration_anchor(anchor + 1);
        for (index, arg) in args.iter_mut().enumerate() {
            *arg = self.iteration_anchor(anchor + 2 + index);
        }
        self.pop_iteration_anchors_to(anchor);
        observed
    }

    pub(crate) fn observe_class_constructor_field_transitions(
        &mut self,
        context: &ExecutionContext,
        new_target: Value,
    ) -> Result<(), VmError> {
        let Some(class) = new_target.as_class_constructor() else {
            return Ok(());
        };
        let super_constructor = class.ctor_proto(&self.gc_heap);
        let class_callable = class.ctor(&self.gc_heap);
        let base_callable = if super_constructor.is_undefined() {
            class_callable
        } else {
            super_constructor
                .as_class_constructor()
                .map(|class| class.ctor(&self.gc_heap))
                .unwrap_or(super_constructor)
        };
        let Some(base_function_id) = base_callable.as_function().or_else(|| {
            base_callable
                .as_closure(&self.gc_heap)
                .map(|closure| closure.function_id())
        }) else {
            return Ok(());
        };
        let derived_callable = class_callable;
        let Some(derived_function_id) = derived_callable.as_function().or_else(|| {
            derived_callable
                .as_closure(&self.gc_heap)
                .map(|closure| closure.function_id())
        }) else {
            return Ok(());
        };
        let mut chain_functions = smallvec::SmallVec::<[u32; 2]>::new();
        chain_functions.push(base_function_id);
        if derived_function_id != base_function_id {
            chain_functions.push(derived_function_id);
        }
        let mut store_count = 0usize;
        for function_id in chain_functions {
            store_count += self.constructor_field_count(context, function_id);
        }
        if store_count == 0 || store_count > crate::object::MAX_INLINE_CAPACITY {
            return Ok(());
        }

        let roots = ConstructorRoots::new(base_callable, new_target);
        roots
            .prototype
            .set(Value::object(class.prototype(&self.gc_heap)));
        otter_gc::GcHeap::with_owned_roots(
            self,
            |vm| &mut vm.gc_heap,
            roots,
            |vm, roots| {
                let layout = vm.constructor_layout_for_receiver(
                    base_function_id,
                    roots.new_target.get(),
                    roots.prototype.get(),
                    |_, _| store_count,
                )?;
                if layout.is_null() {
                    return Ok(());
                }
                let root = vm.gc_heap.read_payload(
                    layout,
                    crate::constructor_layout::ConstructorLayoutBody::root,
                );
                roots.layout.set(layout);
                vm.prepare_constructor_field_transitions(context, base_function_id, root, roots)?;
                Ok(())
            },
        )
    }

    fn prepare_constructor_field_transitions(
        &mut self,
        context: &ExecutionContext,
        base_function_id: u32,
        root: crate::object::ShapeHandle,
        roots: &ConstructorRoots,
    ) -> Result<usize, VmError> {
        if crate::object::shape_body::state_of(root).is_provisional() {
            return Ok(0);
        }
        let new_target = roots.new_target.get();
        let layout = roots.layout.get();
        // Only a class wrapper or exact ordinary new.target admits this
        // source-proven shape preparation. It reserves field capacity and
        // records the prototype proof consumed by receiver allocation plans.
        // Executable property feedback owns generated StoreProperty programs;
        // receiver preparation never retires code for another closure's root.
        // Other new.targets keep canonical Reflect.construct preparation.
        let class_new_target = new_target.is_class_constructor();
        let callable_new_target = new_target
            .as_class_constructor()
            .map(|class| class.ctor(&self.gc_heap))
            .unwrap_or(new_target);
        let new_target_function_id = callable_new_target.as_function().or_else(|| {
            callable_new_target
                .as_closure(&self.gc_heap)
                .map(|closure| closure.function_id())
        });
        if !class_new_target && new_target_function_id != Some(base_function_id) {
            return Ok(0);
        }
        let Some(mut prototype_object) = roots.prototype.get().as_object() else {
            return Ok(0);
        };
        // First publication migrated and registered the entire selected
        // ordinary chain. Its owned proof cannot revive after any mutation.
        // An exact finalized root and collector-updated prototype therefore
        // reuse that result before another chain walk, shape registration or
        // watchpoint lock/Arc clone. A changed prototype/root or invalid proof
        // follows the same canonical preparation below.
        if !layout.is_null()
            && let Some(capacity) = self.gc_heap.read_payload(layout, |body| {
                body.prepared_capacity(root, roots.prototype.get())
            })
        {
            return Ok(capacity);
        }

        // Class prototypes are initially assembled in dictionary storage. A
        // generated guard cannot name that mutable identity, so converge the
        // selected prototype chain onto the ordinary hidden-class path before
        // recording it. The migration roots and refreshes `prototype_object`.
        self.migrate_slow_to_fast(&mut prototype_object);
        roots.prototype.set(Value::object(prototype_object));
        let Some(prototype_validity) =
            crate::object::prototype_validity::chain_validity(prototype_object, &self.gc_heap)
        else {
            return Ok(0);
        };

        // The verifier already rejected duplicate initializer names and
        // deduplicated capacity hints. Only a derived suffix can collide
        // with the base, including when the two pools belong to different chunks.
        let derived = new_target_function_id.filter(|&id| id != base_function_id);
        let mut base_names = rustc_hash::FxHashSet::default();
        let mut shape = root;
        let mut slot = 0u16;
        'functions: for function_id in std::iter::once(base_function_id).chain(derived) {
            let Ok(entry) = self.entry_function(Some(context), function_id) else {
                return Ok(usize::from(slot));
            };
            let Ok(Some(function)) = entry.body() else {
                return Ok(usize::from(slot));
            };
            let base = function_id == base_function_id;
            if !base && !function.is_derived_constructor {
                break;
            }
            for index in function.constructor.names() {
                let Some(key) = entry.owner.property_atom(index) else {
                    return Ok(usize::from(slot));
                };
                let name = key.name();
                if base && derived.is_some() {
                    base_names.insert(key.atom().id());
                }
                // Each transition below allocates a shape; the prototype is
                // read back from its rooted slot every step.
                let Some(prototype_object) = roots.prototype.get().as_object() else {
                    return Ok(usize::from(slot));
                };
                // The prepared prefix ends at a repeated name or one the
                // prototype chain already has; it is published as it stands,
                // guarded by the chain's validity like any other preparation.
                if (!base && base_names.contains(&key.atom().id()))
                    || !matches!(
                        crate::object::lookup(prototype_object, &self.gc_heap, name),
                        crate::object::PropertyLookup::Absent
                    )
                {
                    break 'functions;
                }
                shape = if let Some(child) = self.shape_runtime.child_if_cached(
                    &self.gc_heap,
                    shape,
                    name,
                    crate::object::PropertyFlags::data_default(),
                    false,
                ) {
                    child
                } else {
                    self.shape_runtime
                        .child_with_roots(
                            &mut self.gc_heap,
                            shape,
                            name,
                            crate::object::PropertyFlags::data_default(),
                            false,
                            &mut |_| {},
                        )
                        .map_err(VmError::from)?
                };
                slot = slot.checked_add(1).ok_or(VmError::InvalidOperand)?;
            }
            if base && let ConstructorSource::Initialize(init) = &function.constructor {
                self.publish_constructor_plan(function_id, root, shape, init, |i| {
                    Some(entry.owner.property_atom(i)?.atom().id())
                });
            }
        }
        // Preparation belongs to the actual family, rather than a root-id
        // side map. Its GC allocation accounts these scalar/Arc payload bytes
        // and releases them with the family. No additional moving root is
        // cached, and a partially prepared prefix above is never published.
        let capacity = usize::from(slot);
        let layout = roots.layout.get();
        // The void migrator can stop after an allocation refusal. A chain
        // proof may still cover dictionary links, so it alone cannot prove
        // whole-chain migration finished. Such a partial result stays uncached
        // and retries canonical migration on the next receiver preparation.
        if !layout.is_null()
            && crate::constructor_layout::ConstructorLayoutBody::preparation_chain_is_ordinary(
                roots.prototype.get(),
                &self.gc_heap,
            )
        {
            self.gc_heap.store_with(
                layout,
                root,
                (capacity, prototype_validity),
                |body, root, (capacity, validity)| {
                    body.publish_preparation(root, capacity, validity);
                },
            );
        }
        Ok(capacity)
    }
}
