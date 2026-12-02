//! Encode WebIDL scalar strings into UTF-8 byte views.
//!
//! # Contents
//! - [`encode`] transfers an owned UTF-8 buffer to a fresh Uint8Array.
//! - [`encode_into`] writes the longest whole-scalar prefix into a live view.
//!
//! # Invariants
//! - Source coercion runs exactly once before accessing the destination.
//! - `read` counts UTF-16 code units and `written` counts bytes.
//! - No JavaScript allocation or reentry occurs while borrowing the destination.
//!
//! # See also
//! - <https://encoding.spec.whatwg.org/#interface-textencoder>

use otter_runtime::marshal::MarshalCx;
use otter_runtime::{
    RuntimeNativeCtx, RuntimeNativeError, RuntimeValue, ValueWindow, runtime_type_error,
};

pub(crate) fn encode(
    ctx: &mut RuntimeNativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<RuntimeValue, RuntimeNativeError> {
    ctx.scope(|scope| {
        let mut cx = MarshalCx::new(scope);
        let source = cx.park(args.first().copied().unwrap_or_default());
        let text = cx
            .as_string_lossy(source)
            .ok_or_else(|| runtime_type_error("TextEncoder.encode", "Expected a scalar string"))?;
        let view = cx
            .uint8_array_from_bytes(text.into_bytes())
            .map_err(|e| e.into_native("TextEncoder.encode"))?;
        Ok(cx.escape(view))
    })
}

pub(crate) fn encode_into(
    ctx: &mut RuntimeNativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<RuntimeValue, RuntimeNativeError> {
    const NAME: &str = "TextEncoder.encodeInto";
    ctx.scope(|scope| {
        let mut cx = MarshalCx::new(scope);
        let source = cx.park(args.first().copied().unwrap_or_default());
        let dest = cx.park(args.get(1).copied().unwrap_or_default());
        let text = cx
            .as_string_lossy(source)
            .ok_or_else(|| runtime_type_error(NAME, "Expected a scalar string"))?;
        let (read, written) = cx
            .with_uint8_array_mut(dest, |bytes| {
                let end = text.floor_char_boundary(bytes.len().min(text.len()));
                let prefix = &text[..end];
                bytes[..end].copy_from_slice(prefix.as_bytes());
                (prefix.encode_utf16().count(), end)
            })
            .ok_or_else(|| runtime_type_error(NAME, "Expected a Uint8Array destination"))?;
        let result = cx.object().map_err(|e| e.into_native(NAME))?;
        let read = cx.number(read as f64);
        let written = cx.number(written as f64);
        cx.set(result, "read", read)
            .map_err(|e| e.into_native(NAME))?;
        cx.set(result, "written", written)
            .map_err(|e| e.into_native(NAME))?;
        Ok(cx.escape(result))
    })
}
