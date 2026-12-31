//! Shared proofs of ordinary prototype chains.
//!
//! # Contents
//! - [`PrototypeValidity`] owns one address-stable validity word and the
//!   flags of the generations subscribed to it.
//! - [`ObjectWatchpoints`] lazily records a sidecar's independent chain and
//!   dictionary layout proofs plus weak subscriptions from descendant chains.
//! - [`chain_validity`] captures or reuses a complete ordinary-chain proof.
//! - [`capture_chain`] also lets a cold lookup inspect each link during capture.
//!
//! # Invariants
//! - A chain head owns its proof directly. Only its ancestors have weak
//!   subscriptions. Reading and invalidating unwatched objects need no lock.
//! - Invalid cells never become valid again. Rebuilding a proof allocates a
//!   different cell, and every compiled consumer retains its own cell.
//! - Invalidation sets every subscribed generation's dependency flag once.
//! - Registrations contain no GC pointers. Moving objects retain their
//!   sidecars, and weak subscriptions cannot keep a dead proof alive.
//! - The mutator publishes and retires proofs. Compiler workers may clone
//!   them concurrently under a read guard. No guard spans reentry or GC.
//!   Generated guards read only the separately owned atomic validity word.
//! - Capture neither allocates GC cells nor invokes JavaScript. Acquired
//!   immutable prototype-role state proves the sidecar/watchpoint registration
//!   published with its instance root; opaque links refuse the proof.
//! - Snapshot restore starts with empty watchpoints; cells and subscriptions
//!   are owned by one isolate and never copied from a captured heap image.
//!
//! # See also
//! - [`super::shape_body`] for prototype identity and traced holder references.
//! - [`super::shape_transition`] for stores depending on absent inherited keys.

use once_cell::race::OnceBox;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockWriteGuard, Weak};

use super::{JsObject, ObjectPrototype, ShapeId};
use crate::code_dependencies::DependencyFlag;

/// Address-stable proof retained by ICs and code generations.
///
/// Native guards receive the address of `valid` while an IC or compiled
/// generation retains an owning reference to the cell.
#[derive(Debug)]
#[repr(C)]
pub(crate) struct PrototypeValidity {
    valid: AtomicU32,
    identity: ShapeId,
    /// Flags of installed generations that rely on this proof without
    /// reading `valid`; invalidation sets each one.
    subscribers: Mutex<Vec<Arc<DependencyFlag>>>,
}

impl PartialEq for PrototypeValidity {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for PrototypeValidity {}

/// Receiver-owned slot or a chain-proven inherited method holder.
#[derive(Debug, Clone)]
pub(crate) struct MethodLookupProof {
    pub(crate) validity: Option<Arc<PrototypeValidity>>,
    pub(crate) holder_root: ShapeId,
}

impl MethodLookupProof {
    /// The proof of a slot the receiver owns: its hidden class alone fixes it.
    pub(crate) fn own() -> Self {
        Self {
            validity: None,
            holder_root: ShapeId::UNASSIGNED,
        }
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        self.holder_root == other.holder_root && self.validity == other.validity
    }
}

impl PrototypeValidity {
    fn new(identity: ShapeId) -> Arc<Self> {
        Arc::new(Self {
            valid: AtomicU32::new(1),
            identity,
            subscribers: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.valid.load(Ordering::Acquire) != 0
    }

    fn invalidate(&self) {
        if self.valid.swap(0, Ordering::Release) != 0 {
            for flag in self
                .subscribers
                .lock()
                .expect("prototype validity subscribers")
                .drain(..)
            {
                flag.set();
            }
        }
    }

    /// Subscribe `flag` to this proof's invalidation.
    pub(crate) fn subscribe(&self, flag: &Arc<DependencyFlag>) {
        self.subscribers
            .lock()
            .expect("prototype validity subscribers")
            .push(Arc::clone(flag));
    }

    /// Drop every subscription of `flag`.
    pub(crate) fn unsubscribe(&self, flag: &Arc<DependencyFlag>) {
        self.subscribers
            .lock()
            .expect("prototype validity subscribers")
            .retain(|subscriber| !Arc::ptr_eq(subscriber, flag));
    }

    pub(crate) fn address(&self) -> usize {
        &self.valid as *const AtomicU32 as usize
    }

    pub(crate) fn identity(&self) -> u64 {
        self.identity.raw()
    }
}

const _: () = assert!(std::mem::offset_of!(PrototypeValidity, valid) == 0);

#[derive(Debug, Default)]
struct WatchpointState {
    chain: Option<Arc<PrototypeValidity>>,
    layout: Option<Arc<PrototypeValidity>>,
    subscribers: Vec<Weak<PrototypeValidity>>,
    /// Subscriber count at which the next subscription drops dead and
    /// invalidated entries: twice the live count the last sweep kept, so
    /// sweeps cost amortized O(1) per subscription.
    sweep_at: usize,
}

/// Fewest subscribers a prototype keeps before it sweeps dead entries.
const MIN_SWEEP_SUBSCRIBERS: usize = 16;

/// One nullable pointer per sidecar. The first registration allocates the
/// registry together with its lock. Both proof kinds share it.
#[derive(Debug, Default)]
pub(super) struct ObjectWatchpoints(OnceBox<RwLock<WatchpointState>>);

const _: () = assert!(size_of::<ObjectWatchpoints>() == size_of::<usize>());

impl ObjectWatchpoints {
    fn existing(&self) -> Option<RwLockWriteGuard<'_, WatchpointState>> {
        Some(self.0.get()?.write().expect("watchpoint registry"))
    }

    fn register(&self) -> RwLockWriteGuard<'_, WatchpointState> {
        self.0
            .get_or_init(Default::default)
            .write()
            .expect("watchpoint registry")
    }

    pub(super) fn invalidate_chain(&self) {
        let Some(mut state) = self.existing() else {
            return;
        };
        if let Some(cell) = state.chain.take() {
            cell.invalidate();
        }
        for subscriber in state.subscribers.drain(..) {
            if let Some(cell) = subscriber.upgrade() {
                cell.invalidate();
            }
        }
    }

    fn current_chain(&self) -> Option<Arc<PrototypeValidity>> {
        self.0
            .get()?
            .read()
            .expect("watchpoint registry")
            .chain
            .as_ref()
            .filter(|cell| cell.is_valid())
            .cloned()
    }

    fn publish_chain(&self, cell: &Arc<PrototypeValidity>) {
        self.register().chain = Some(Arc::clone(cell));
    }

    fn subscribe(&self, cell: &Arc<PrototypeValidity>) {
        let mut state = self.register();
        if state.subscribers.len() >= state.sweep_at {
            state
                .subscribers
                .retain(|weak| weak.upgrade().is_some_and(|cell| cell.is_valid()));
            state.sweep_at = (state.subscribers.len() * 2).max(MIN_SWEEP_SUBSCRIBERS);
        }
        state.subscribers.push(Arc::downgrade(cell));
    }

    /// Retire the current layout without disturbing prototype chains.
    pub(super) fn invalidate_layout(&self) {
        if let Some(mut state) = self.existing()
            && let Some(cell) = state.layout.take()
        {
            cell.invalidate();
        }
    }

    /// The proof of the current layout, if one was created and still holds.
    pub(super) fn current_layout(&self) -> Option<Arc<PrototypeValidity>> {
        self.0
            .get()?
            .read()
            .expect("watchpoint registry")
            .layout
            .as_ref()
            .filter(|cell| cell.is_valid())
            .cloned()
    }

    /// Generated code can use a subscribed slot without another epoch,
    /// shape or bounds guard until the dictionary layout advances.
    pub(super) fn layout_or_new(&self, identity: ShapeId) -> Arc<PrototypeValidity> {
        let mut state = self.register();
        match state.layout.as_ref().filter(|cell| cell.is_valid()) {
            Some(cell) => Arc::clone(cell),
            None => Arc::clone(state.layout.insert(PrototypeValidity::new(identity))),
        }
    }
}

/// The proof the chain starting at `first` already has, creating none.
pub(crate) fn current_chain_validity(
    first: JsObject,
    heap: &impl crate::heap_read::HeapRead,
) -> Option<Arc<PrototypeValidity>> {
    heap.read_payload(first, |body| {
        body.with_exotic(|exotic| exotic.watchpoints.current_chain())
            .flatten()
    })
}

/// Capture the chain starting at `first`, including that prototype itself.
/// An opaque or cyclic chain cannot supply an ordinary-chain proof.
pub(crate) fn chain_validity(
    first: JsObject,
    heap: &impl crate::heap_read::HeapRead,
) -> Option<Arc<PrototypeValidity>> {
    current_chain_validity(first, heap).or_else(|| capture_chain(first, heap, |_| Some(())).ok())
}

/// Capture a missing proof. The visitor may read descriptors or decline
/// the proof. No subscription is installed until all links are validated.
/// The visitor must not mutate the chain, allocate GC cells or run JS.
/// Failure identifies the first unvisited base and its distance from the
/// receiver. No reference to this cursor may survive a safepoint.
pub(crate) fn capture_chain(
    first: JsObject,
    heap: &impl crate::heap_read::HeapRead,
    mut visit: impl FnMut(JsObject) -> Option<()>,
) -> Result<Arc<PrototypeValidity>, (crate::Value, usize)> {
    let mut link = |object: JsObject| {
        let link = heap.read_payload(object, |body| {
            if !body.state().is_prototype() || body.chain_link_opaque() {
                return None;
            }
            let root = body.with_exotic(|exotic| exotic.instance_root)?;
            (!root.is_null()).then(|| (body.prototype(), root))
        })?;
        visit(object)?;
        Some(link)
    };
    let (mut next, root) = link(first).ok_or((crate::Value::object(first), 1))?;
    let mut ancestors = smallvec::SmallVec::<[JsObject; 4]>::new();
    loop {
        match next {
            ObjectPrototype::Null => break,
            ObjectPrototype::Object(parent) => {
                let hops = ancestors.len() + 2;
                if hops >= super::PROTO_CHAIN_HARD_CAP {
                    return Err((crate::Value::object(parent), hops));
                }
                next = link(parent).ok_or((crate::Value::object(parent), hops))?.0;
                ancestors.push(parent);
            }
            ObjectPrototype::Proxy(_) | ObjectPrototype::Value(_) => {
                return Err((
                    next.as_value().expect("non-null prototype"),
                    ancestors.len() + 2,
                ));
            }
        }
    }

    let identity = heap.read_payload(root, super::shape_body::ShapeBody::id);
    let cell = PrototypeValidity::new(identity);
    for prototype in ancestors {
        heap.read_payload(prototype, |body| {
            body.with_exotic(|exotic| exotic.watchpoints.subscribe(&cell))
                .expect("registered prototype sidecar");
        });
    }
    heap.read_payload(first, |body| {
        body.with_exotic(|exotic| exotic.watchpoints.publish_chain(&cell))
            .expect("registered prototype sidecar");
    });
    Ok(cell)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiler_can_read_layout_during_mutator_registration() {
        let watches = ObjectWatchpoints::default();
        let layout = watches.layout_or_new(ShapeId::UNASSIGNED);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..1024 {
                    assert!(Arc::ptr_eq(&watches.current_layout().unwrap(), &layout));
                }
            });
            for _ in 0..1024 {
                assert!(Arc::ptr_eq(
                    &watches.layout_or_new(ShapeId::UNASSIGNED),
                    &layout
                ));
            }
        });
        watches.invalidate_layout();
        assert!(!layout.is_valid());
    }

    #[test]
    fn unwatched_objects_stay_empty_and_proofs_retire_independently() {
        let watches = ObjectWatchpoints::default();
        assert!(watches.current_chain().is_none());
        assert!(watches.current_layout().is_none());
        watches.invalidate_chain();
        watches.invalidate_layout();
        assert!(watches.0.get().is_none());

        let proof = PrototypeValidity::new(ShapeId::UNASSIGNED);
        watches.publish_chain(&proof);
        let layout = watches.layout_or_new(ShapeId::UNASSIGNED);
        assert_eq!(watches.current_layout().as_ref(), Some(&layout));
        watches.invalidate_layout();
        assert!(!layout.is_valid());
        assert!(proof.is_valid());
        let rebuilt = watches.layout_or_new(ShapeId::UNASSIGNED);
        watches.invalidate_chain();
        assert!(!proof.is_valid());
        assert!(rebuilt.is_valid());
    }

    #[test]
    fn invalidation_retires_every_dependent_chain() {
        let watches = ObjectWatchpoints::default();
        let left = PrototypeValidity::new(ShapeId::UNASSIGNED);
        let right = PrototypeValidity::new(ShapeId::UNASSIGNED);
        watches.subscribe(&left);
        watches.subscribe(&right);
        watches.invalidate_chain();
        assert!(!left.is_valid());
        assert!(!right.is_valid());
        let rebuilt = PrototypeValidity::new(ShapeId::UNASSIGNED);
        watches.subscribe(&rebuilt);
        assert!(rebuilt.is_valid());
        assert!(!left.is_valid());
        assert_ne!(left.address(), rebuilt.address());
    }

    #[test]
    fn invalidation_sets_subscribed_dependency_flags_once() {
        let watches = ObjectWatchpoints::default();
        let proof = PrototypeValidity::new(ShapeId::UNASSIGNED);
        watches.subscribe(&proof);
        let subscribed = DependencyFlag::new();
        let retired = DependencyFlag::new();
        proof.subscribe(&subscribed);
        proof.subscribe(&retired);
        proof.unsubscribe(&retired);
        watches.invalidate_chain();
        assert!(subscribed.is_set());
        assert!(!retired.is_set());
        assert!(proof.subscribers.lock().unwrap().is_empty());
    }

    #[test]
    fn subscriptions_do_not_retain_unused_proofs() {
        let watches = ObjectWatchpoints::default();
        let proof = PrototypeValidity::new(ShapeId::UNASSIGNED);
        let weak = Arc::downgrade(&proof);
        watches.subscribe(&proof);
        drop(proof);
        assert!(weak.upgrade().is_none());
        watches.invalidate_chain();
    }

    #[test]
    fn restored_prototypes_own_independent_watchpoints() {
        let mut donor = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        donor.gc_heap_mut().set_tenure_all(true);
        let mut prototype = donor.realm_intrinsics().object_prototype().unwrap();
        donor.migrate_slow_to_fast(&mut prototype);
        let original = chain_validity(prototype, donor.gc_heap()).unwrap();
        let snapshot = donor.capture_isolate_snapshot().unwrap();
        for _ in 0..3 {
            let mut restored = crate::Interpreter::from_isolate_snapshot(
                &snapshot,
                &otter_resource::ResourceAccount::default(),
            )
            .unwrap();
            let mut prototype = restored.realm_intrinsics().object_prototype().unwrap();
            let proof = chain_validity(prototype, restored.gc_heap()).unwrap();
            assert!(!Arc::ptr_eq(&proof, &original));
            restored
                .create_data_property(&mut prototype, "restoredProof", crate::Value::boolean(true))
                .expect("restored prototype property construction");
            assert!(!proof.is_valid());
            assert!(original.is_valid());
            drop(restored);
            assert!(original.is_valid());
        }
    }
}
