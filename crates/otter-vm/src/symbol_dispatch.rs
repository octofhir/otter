//! `Symbol` namespace static dispatch — `Symbol(...)`, `Symbol.for`,
//! `Symbol.keyFor`, and the well-known accessor table.
//!
//! # Contents
//! - [`Interpreter::symbol_load`] resolves the internal well-known symbols
//!   for `with` and iterator delegation independently of global bindings.
//! - [`call`] — handle `Symbol(...)` (constructor form) and
//!   `Symbol.<method>(args...)` (currently `for` / `keyFor`).
//! - [`SymbolError`] — failure mode the dispatcher converts to
//!   `VmError`.
//!
//! # Invariants
//! - `Symbol(...)` returns a **fresh** primitive symbol per call;
//!   calling with `new` is rejected by the spec but the foundation
//!   does not yet thread that distinction through the runtime, so
//!   the bare-call path is the only supported shape.
//! - Well-known symbol values are returned as a stable singleton
//!   per [`crate::WellKnownSymbols`].
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-symbol-objects>
//! - <https://tc39.es/ecma262/#sec-symbol.for>
//! - <https://tc39.es/ecma262/#sec-symbol.keyfor>

use crate::ValueWindow;
use crate::string::JsString;
use crate::symbol::WellKnown;
use crate::{Interpreter, JsSymbol, Value};

/// Failure modes of a Symbol call.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum SymbolError {
    /// Argument was the wrong type for the called member.
    #[error("Symbol.{name}: argument {index} {reason}")]
    BadArgument {
        /// JS-visible member name.
        name: &'static str,
        /// Argument index (0-based).
        index: u16,
        /// Short reason.
        reason: &'static str,
    },
    /// Allocation failed (heap cap exhausted).
    #[error("out of memory: requested {requested_bytes} bytes, heap limit {heap_limit_bytes}")]
    OutOfMemory {
        /// Bytes requested.
        requested_bytes: u64,
        /// Heap cap (`0` = unlimited).
        heap_limit_bytes: u64,
    },
}

impl From<otter_gc::OutOfMemory> for SymbolError {
    fn from(err: otter_gc::OutOfMemory) -> Self {
        Self::OutOfMemory {
            requested_bytes: err.requested_bytes(),
            heap_limit_bytes: err.heap_limit_bytes(),
        }
    }
}

impl From<crate::symbol::SymbolRegistryError> for SymbolError {
    fn from(err: crate::symbol::SymbolRegistryError) -> Self {
        match err {
            crate::symbol::SymbolRegistryError::OutOfMemory(e) => e.into(),
        }
    }
}

impl Interpreter {
    /// Internal language operations use the intrinsic symbol even when
    /// JavaScript has replaced the global Symbol constructor.
    pub(crate) fn symbol_load(
        &self,
        context: &crate::ExecutionContext,
        name_idx: u32,
    ) -> Result<Value, crate::VmError> {
        let tag = context
            .string_constant_str(name_idx)
            .and_then(WellKnown::from_name)
            .ok_or(crate::VmError::InvalidOperand)?;
        Ok(Value::symbol(self.well_known_symbols().get(tag)))
    }
}

/// Sentinel name used by the compiler when lowering a bare
/// `Symbol(...)` call (no method member). Empty string is reserved
/// since it would be a syntax error as a property name.
pub const CONSTRUCTOR_SENTINEL: &str = "";

/// Dispatch `Symbol(desc)` ([`SymbolMethod::Construct`]) or
/// `Symbol.<method>(args...)`. Routes the typed
/// [`SymbolMethod`] emitted by the compiler.
pub fn call(
    interp: &mut Interpreter,
    method: otter_bytecode::method_id::SymbolMethod,
    args: ValueWindow<'_>,
) -> Result<Value, SymbolError> {
    use otter_bytecode::method_id::SymbolMethod as M;
    match method {
        // Bare `Symbol(desc)` — fresh primitive symbol per call.
        // Spec §20.4.1.1.
        M::Construct => construct_symbol(interp, args),
        M::For => symbol_for(interp, args),
        M::KeyFor => symbol_key_for(interp, args),
    }
}

/// `Symbol(desc)` — Spec §20.4.1.1 (called as a function, not
/// `new Symbol(desc)`). Returns a fresh primitive symbol; spec
/// rejects the `new` form (TypeError) but the foundation has no
/// dedicated path for that today.
fn construct_symbol(interp: &mut Interpreter, args: ValueWindow<'_>) -> Result<Value, SymbolError> {
    let description = if let Some(first) = args.first() {
        if first.is_undefined() {
            None
        } else if let Some(s) = first.as_string(&interp.gc_heap) {
            Some(s)
        } else if first.is_symbol() {
            return Err(SymbolError::BadArgument {
                name: "Symbol",
                index: 0,
                reason: "Cannot convert a Symbol value to a string",
            });
        } else {
            // Spec coerces to string with `ToString`. Foundation
            // narrows to non-Symbol primitives plus a fallback to
            // `display_string` for Object operands.
            let rendered =
                JsString::from_str(&first.display_string(&interp.gc_heap), interp.gc_heap_mut())?;
            Some(rendered)
        }
    } else {
        None
    };
    let sym = JsSymbol::new(&mut interp.gc_heap, description)?;
    Ok(Value::symbol(sym))
}

/// `Symbol.for(key)` — Spec §20.4.2.4. Coerces `key` to a string
/// (spec uses `ToString`) and looks up / inserts in the registry.
fn symbol_for(interp: &mut Interpreter, args: ValueWindow<'_>) -> Result<Value, SymbolError> {
    let key = key_argument(args, &interp.gc_heap, "for")?;
    let sym = interp.symbol_for_key(&key)?;
    Ok(Value::symbol(sym))
}

/// `Symbol.keyFor(sym)` — Spec §20.4.2.6.
fn symbol_key_for(interp: &mut Interpreter, args: ValueWindow<'_>) -> Result<Value, SymbolError> {
    let sym = args
        .first()
        .and_then(|v| v.as_symbol(&interp.gc_heap))
        .ok_or(SymbolError::BadArgument {
            name: "keyFor",
            index: 0,
            reason: "must be a symbol",
        })?;
    match interp.symbol_registry().key_for(sym) {
        Some(key) => {
            let s = JsString::from_key_spelling(&key, interp.gc_heap_mut())?;
            Ok(Value::string(s))
        }
        None => Ok(Value::undefined()),
    }
}

/// Coerce the first argument of a registry call to its key spelling.
/// Spec invokes ToString; foundation accepts strings and
/// non-`Symbol` primitives directly.
fn key_argument(
    args: ValueWindow<'_>,
    heap: &otter_gc::GcHeap,
    name: &'static str,
) -> Result<String, SymbolError> {
    let Some(first) = args.first() else {
        return Ok("undefined".to_string());
    };
    if first.is_undefined() {
        return Ok("undefined".to_string());
    }
    if let Some(s) = first.as_string(heap) {
        return Ok(s.to_key_spelling(heap));
    }
    if first.is_symbol() {
        return Err(SymbolError::BadArgument {
            name,
            index: 0,
            reason: "key must not be a symbol",
        });
    }
    Ok(first.display_string(heap))
}
