//! Collector access to VM word maps.
//!
//! # Contents
//! - A closed set of engine-owned maps, including detached activations.
//! - Copy-only marking and synchronous forwarding of compressed words.
//!
//! # Invariants
//! Only these internal walks can supply addresses. The collector never
//! receives them. A slot must remain live for its callback; moving slots
//! must belong to writable storage. Pinned words are never written back.
//!
//! # See also
//! - [crate::runtime_state::RuntimeState] and [otter_gc::RootTrace].

use otter_gc::{GcEdge, RootSet, RootTrace, raw::RawGc};

pub(crate) enum RootWords<'a> {
    Interpreter(&'a crate::Interpreter),
    RealmState(&'a crate::RealmState),
    Detached(&'a crate::ActivationStack),
    #[cfg(test)]
    Registry(&'a crate::jit_registry::JitCodeRegistry),
    #[cfg(test)]
    Compiled(&'a [crate::jit_roots::CompilationRoot]),
}

impl RootWords<'_> {
    fn walk(self, set: RootSet, visit: &mut crate::gc_trace::GcRootVisitor<'_>) {
        match self {
            Self::Interpreter(vm) => {
                crate::runtime_state::RuntimeState::new(vm).trace_roots(set, visit)
            }
            Self::RealmState(realm) => realm.trace_roots(visit),
            Self::Detached(stack) => {
                for frame in stack.iter() {
                    frame.trace_frame_slots(visit);
                }
            }
            #[cfg(test)]
            Self::Registry(registry) => registry.trace_retained_roots(visit, set == RootSet::Young),
            #[cfg(test)]
            Self::Compiled(roots) => {
                for root in roots {
                    root.trace(visit);
                }
            }
        }
    }

    pub(crate) fn trace(self, trace: &mut RootTrace<'_>) {
        match trace {
            RootTrace::Mark(visit) => self.walk(RootSet::All, &mut |slot| {
                // SAFETY: the owner keeps each initialized word live for this callback.
                if let Some(edge) = GcEdge::from_raw(unsafe { slot.read() }) {
                    visit(edge);
                }
            }),
            RootTrace::Relocate(pass) => self.walk(RootSet::Young, &mut |slot| {
                // SAFETY: the map supplies a live compressed word under the GC pause.
                let before = unsafe { slot.read() };
                if let Some(edge) = GcEdge::from_raw(before) {
                    let after = RawGc(pass.forward(edge));
                    if after != before {
                        // SAFETY: only moving homes need writeback, under the same pause.
                        unsafe { slot.write(after) };
                    }
                }
            }),
        }
    }
}
