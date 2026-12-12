//! Decode complete UTF-8 chunks for the Web `TextDecoder` shim.
//!
//! # Contents
//! - [`decode_utf8`] - convert bytes to one JavaScript string.
//!
//! # Invariants
//! - The shim owns BOM and streaming state and passes the exact input view.
//! - The bytes are owned while the resulting string is allocated in the VM.
//!
//! # See also
//! - <https://encoding.spec.whatwg.org/#utf-8-decoder>

use std::borrow::Cow;

use otter_runtime::marshal::MarshalCx;
use otter_runtime::{
    RuntimeNativeCtx, RuntimeNativeError, RuntimeValue, ValueWindow, runtime_type_error,
};

pub(crate) fn decode_utf8(
    ctx: &mut RuntimeNativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<RuntimeValue, RuntimeNativeError> {
    let input = args.first().copied().unwrap_or_default();
    let fatal = args.get(1).and_then(|flag| flag.as_boolean()) == Some(true);
    ctx.scope(|scope| {
        let mut cx = MarshalCx::new(scope);
        let input = cx.park(input);
        let bytes = cx
            .buffer_source_bytes(input)
            .ok_or_else(|| runtime_type_error("TextDecoder", "Expected a BufferSource"))?;
        let text =
            if fatal {
                Cow::Borrowed(std::str::from_utf8(&bytes).map_err(|_| {
                    runtime_type_error("TextDecoder", "The encoded data was not valid")
                })?)
            } else {
                String::from_utf8_lossy(&bytes)
            };
        let value = cx
            .string(&text)
            .map_err(|error| error.into_native("TextDecoder"))?;
        Ok(cx.escape(value))
    })
}
