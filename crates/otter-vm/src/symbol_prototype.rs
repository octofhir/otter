//! `Symbol.prototype.*` native implementations.
//!
//! The methods exposed here are installed on the realm
//! `Symbol.prototype` as NativeCtx natives. Primitive symbol method
//! calls front-run through `method_ops` only to decide whether the
//! prototype lookup should be attempted; invocation still uses
//! §7.3.11 `GetMethod` + §7.3.14 `Call`.
//!
//! # Contents
//! - [`SYMBOL_PROTOTYPE_METHODS`] — native method specs installed on
//!   the global `Symbol.prototype`.
//!
//! # Invariants
//! - Receivers must be primitive symbols or Symbol wrapper objects.
//! - Methods return primitive [`Value`]s.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-symbol-prototype-object>

use crate::ValueWindow;
use crate::js_surface::{Attr, MethodSpec};
use crate::string::JsString;
use crate::{JsSymbol, NativeCall, NativeCtx, NativeError, Value};

/// Native `Symbol.prototype` method specs.
pub static SYMBOL_PROTOTYPE_METHODS: &[MethodSpec] = &[
    method("toString", 0, symbol_to_string),
    method("valueOf", 0, symbol_value_of),
];

const fn method(
    name: &'static str,
    length: u8,
    call: for<'rt> fn(&mut NativeCtx<'rt>, ValueWindow<'_>) -> Result<Value, NativeError>,
) -> MethodSpec {
    MethodSpec {
        name,
        length,
        attrs: Attr::builtin_function(),
        call: NativeCall::Static(call),
    }
}

/// `true` when `name` is installed on `Symbol.prototype`.
#[must_use]
pub fn is_builtin_method(name: &str) -> bool {
    SYMBOL_PROTOTYPE_METHODS
        .iter()
        .any(|method| method.name == name)
}

fn this_symbol_value(ctx: &NativeCtx<'_>, name: &'static str) -> Result<JsSymbol, NativeError> {
    let this = ctx.this_value().get();
    if let Some(sym) = this.as_symbol(ctx.heap()) {
        return Ok(sym);
    }
    if let Some(obj) = this.as_object()
        && let Some(sym) = crate::object::symbol_data(obj, ctx.heap())
    {
        return Ok(sym);
    }
    Err(NativeError::TypeError {
        name,
        reason: "this is not a Symbol".to_string(),
    })
}

/// §20.4.3.3 `Symbol.prototype.toString`.
fn symbol_to_string(ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let sym = this_symbol_value(ctx, "Symbol.prototype.toString")?;
    let s =
        JsString::from_str(&sym.descriptive_string(ctx.heap()), ctx.heap_mut()).map_err(|_| {
            NativeError::TypeError {
                name: "Symbol.prototype.toString",
                reason: "out of memory".to_string(),
            }
        })?;
    Ok(Value::string(s))
}

/// §20.4.3.4 `Symbol.prototype.valueOf`.
fn symbol_value_of(ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let sym = this_symbol_value(ctx, "Symbol.prototype.valueOf")?;
    Ok(Value::symbol(sym))
}
