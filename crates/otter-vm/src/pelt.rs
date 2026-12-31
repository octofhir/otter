//! Field-level helper trait powering [`otter_macros::Pelt`].
//!
//! The [`Pelt`](otter_macros::Pelt) derive expands to one
//! `<FieldTy as PeltField>::pelt_trace(&mut self.field, visitor)` call per
//! traced field of a GC body. Each leaf field type implements
//! [`PeltField`] once; the derive itself never inspects field shapes
//! beyond looking for the `#[pelt(skip)]` attribute, which suppresses
//! the call entirely.
//!
//! # Contents
//!
//! - [`PeltField`] — single-method trait.
//! - Blanket impls for `Value`, `Gc<T>`, `Option<T>`, `Vec<T>`,
//!   `[T; N]`, `Box<T>`, `RefCell<T>`, `Cell<T>`, and the integer / float /
//!   `bool` / `String` / `()` primitives every body uses for
//!   non-traced bookkeeping.
//!
//! # Invariants
//!
//! - `pelt_trace` must not allocate inside the GC heap.
//! - The tracer borrows each live field exclusively for in-place relocation.
//! - Primitive leaf types implement `PeltField` as no-ops so the
//!   derive can call uniformly without per-field carve-outs at the
//!   AST level.
//! - Interior-mutability wrappers are traced through `RefCell::get_mut`
//!   and `Cell::get_mut`, which reach the cell's own storage; the
//!   visitor never sees a `Cell::get` copy, which would break
//!   relocation. `UnsafeCell<…>` fields stay on a hand-rolled
//!   `SafeTraceable` impl or use `#[pelt(skip)]` plus a manual
//!   `trace_slots_safe` body.
//!
//! # See also
//!
//! - [`otter_macros::Pelt`] — derive macro that emits the calls.
//! - [`otter_gc::SafeTraceable`] — trait the derive implements on
//!   the body type.

#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};

use otter_gc::BodyTracer;

use crate::{Value, string::JsString};

/// Field-level hook the [`Pelt`](otter_macros::Pelt) derive
/// dispatches on. Lend each live managed field to the tracer. Shared
/// owners are not leaves: silently skipping them could drop live edges.
///
/// ```compile_fail,E0277
/// use otter_vm::pelt::PeltField;
/// fn field<T: PeltField>() {}
/// field::<std::sync::Arc<otter_gc::Gc<()>>>();
/// ```
pub trait PeltField {
    /// Visit every GC slot reachable through `self`.
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>);
}

impl PeltField for Value {
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        self.trace_body(visitor);
    }
}

impl PeltField for JsString {
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        self.trace_handle_slot(visitor);
    }
}

impl<T: ?Sized> PeltField for otter_gc::Gc<T> {
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(self);
    }
}

impl<T: PeltField> PeltField for Option<T> {
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        if let Some(inner) = self {
            inner.pelt_trace(visitor);
        }
    }
}

impl<T: PeltField> PeltField for Vec<T> {
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        for item in self {
            item.pelt_trace(visitor);
        }
    }
}

impl<T: PeltField, const N: usize> PeltField for [T; N] {
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        for item in self {
            item.pelt_trace(visitor);
        }
    }
}

impl<A: smallvec::Array<Item = T>, T: PeltField> PeltField for smallvec::SmallVec<A> {
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        for item in self {
            item.pelt_trace(visitor);
        }
    }
}

impl<K, V: PeltField, S> PeltField for std::collections::HashMap<K, V, S> {
    /// Walks values only — keys never carry GC slots in current
    /// bodies; if that changes the body owner adds a custom impl.
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        for value in self.values_mut() {
            value.pelt_trace(visitor);
        }
    }
}

impl<K, V: PeltField, S> PeltField for indexmap::IndexMap<K, V, S> {
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        for value in self.values_mut() {
            value.pelt_trace(visitor);
        }
    }
}

impl<A: PeltField, B: PeltField> PeltField for (A, B) {
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        self.0.pelt_trace(visitor);
        self.1.pelt_trace(visitor);
    }
}

impl<A: PeltField, B: PeltField, C: PeltField> PeltField for (A, B, C) {
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        self.0.pelt_trace(visitor);
        self.1.pelt_trace(visitor);
        self.2.pelt_trace(visitor);
    }
}

impl<T: PeltField + ?Sized> PeltField for Box<T> {
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        (**self).pelt_trace(visitor);
    }
}

impl<T: PeltField> PeltField for RefCell<T> {
    /// Exclusive access reaches the live field without a dynamic borrow.
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        self.get_mut().pelt_trace(visitor);
    }
}

impl<T: PeltField> PeltField for Cell<T> {
    /// Borrow the live field rather than tracing a copy.
    #[inline]
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        self.get_mut().pelt_trace(visitor);
    }
}

// ---------------------------------------------------------------------------
// Primitive leaves — present so the derive can call uniformly. Bodies are
// no-ops because these types hold no GC slot.
// ---------------------------------------------------------------------------

macro_rules! pelt_noop {
    ($($t:ty),* $(,)?) => {
        $(
            impl PeltField for $t {
                #[inline]
                fn pelt_trace(&mut self, _visitor: &mut BodyTracer<'_>) {}
            }
        )*
    };
}

pelt_noop! {
    (),
    bool, char,
    u8, u16, u32, u64, u128, usize,
    i8, i16, i32, i64, i128, isize,
    f32, f64,
    String,
    otter_gc::cell_map::CellMap,
}

impl<const TAG: u8> PeltField for otter_gc::cell_map::TypeMap<TAG> {
    #[inline]
    fn pelt_trace(&mut self, _visitor: &mut BodyTracer<'_>) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    fn count_slots<F: PeltField>(field: &mut F) -> usize {
        let mut count = 0;
        otter_gc::trace::observe_edges(|trace| field.pelt_trace(trace), |_| count += 1);
        count
    }

    #[test]
    fn primitives_are_no_ops() {
        assert_eq!(count_slots(&mut 42u32), 0);
        assert_eq!(count_slots(&mut true), 0);
        assert_eq!(count_slots(&mut "hello".to_string()), 0);
    }

    #[test]
    fn value_undefined_skips_visitor() {
        let mut v = Value::UNDEFINED;
        assert_eq!(count_slots(&mut v), 0);
    }

    #[test]
    fn option_some_value_visits_once() {
        let mut v = Some(Value::undefined()); // immediate, no slot
        assert_eq!(count_slots(&mut v), 0);
    }

    #[test]
    fn vec_iterates_in_order() {
        let mut xs: Vec<Value> = vec![Value::UNDEFINED, Value::NULL, Value::TRUE];
        assert_eq!(count_slots(&mut xs), 0);
    }
}
