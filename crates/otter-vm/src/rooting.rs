//! VM-typed helpers over [`otter_gc::RootScope`].
//!
//! Only composite payloads and individual tagged values use this registry.
//! New code should use typed handle scopes or borrow pending values for
//! the duration of a collecting operation.
//!
//! # Contents
//! - [`RootScopeExt`] — typed `add_*` methods on `RootScope`.
//!
//! # Invariants
//! - Every rooted local must outlive the scope; the `unsafe` on each
//!   method is exactly that obligation.
//!
//! # See also
//! - `otter_gc::root_scope` — the underlying RAII provider.

use otter_gc::RootScope;
use otter_gc::raw::RawGc;

use crate::Value;

unsafe fn trace_value_slot(slot: *mut (), visitor: &mut dyn FnMut(*mut RawGc)) {
    // SAFETY: registered for a `*mut Value` slot by `RootScopeExt::add_value`.
    unsafe { (*slot.cast::<Value>()).trace_value_slot_mut(visitor) }
}

unsafe fn trace_pelt_slot<T: crate::pelt::PeltField>(
    slot: *mut (),
    visitor: &mut dyn FnMut(*mut RawGc),
) {
    // SAFETY: add_pelt registers only an actual stationary T slot.
    unsafe { (&mut *slot.cast::<T>()).pelt_trace(visitor) };
}

/// Typed rooting entry points for VM locals.
#[doc(hidden)]
pub trait RootScopeExt {
    /// Root an engine-owned descriptor or payload slot in place.
    ///
    /// # Safety
    /// The actual slot must remain stationary and outlive the scope.
    unsafe fn add_pelt<T: crate::pelt::PeltField>(&mut self, slot: &mut T);

    /// Root a `Value` local.
    ///
    /// # Safety
    /// `slot` must outlive the scope.
    unsafe fn add_value(&mut self, slot: &mut Value);
}

impl RootScopeExt for RootScope {
    unsafe fn add_pelt<T: crate::pelt::PeltField>(&mut self, slot: &mut T) {
        // SAFETY: contract forwarded to the caller; no copy is registered.
        unsafe { self.add_erased((slot as *mut T).cast::<()>(), trace_pelt_slot::<T>) }
    }

    unsafe fn add_value(&mut self, slot: &mut Value) {
        // SAFETY: contract forwarded to the caller.
        unsafe { self.add_erased((slot as *mut Value).cast::<()>(), trace_value_slot) }
    }
}
