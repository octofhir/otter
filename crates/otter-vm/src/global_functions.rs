//! URI and Annex B string globals.
//!
//! # Contents
//! - Installed native entries and their UTF-16 transformations.
//!
//! # Invariants
//! - Each call performs ToString once before processing the code units.
//! - Malformed URI data raises URIError. Guest throws and allocation
//!   failures keep their original identity.
//!
//! # See also
//! - [crate::coerce::to_js_string_units].

#![forbid(unsafe_code)]

use crate::{JsString, NativeCtx, NativeError, Value, ValueWindow, VmError};

fn input(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    name: &'static str,
) -> Result<Vec<u16>, NativeError> {
    let context = ctx.context_ref();
    ctx.with_turn_parts(|vm, stack| {
        crate::coerce::to_js_string_units(vm, stack, context, &args.argument(0))
            .map_err(|error| error.into_native(vm, name))
    })
}

fn malformed(name: &'static str) -> NativeError {
    NativeError::URIError {
        name,
        reason: "URI malformed".to_owned(),
    }
}

pub(crate) fn encode_uri(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    encode(ctx, args, "encodeURI", false)
}

pub(crate) fn encode_uri_component(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    encode(ctx, args, "encodeURIComponent", true)
}

fn encode(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    name: &'static str,
    component: bool,
) -> Result<Value, NativeError> {
    let out = uri_encode(&input(ctx, args, name)?, component).map_err(|_| malformed(name))?;
    Ok(Value::string(JsString::from_str(&out, ctx.heap_mut())?))
}

pub(crate) fn decode_uri(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    decode(ctx, args, "decodeURI", false)
}

pub(crate) fn decode_uri_component(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    decode(ctx, args, "decodeURIComponent", true)
}

fn decode(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    name: &'static str,
    component: bool,
) -> Result<Value, NativeError> {
    let out = uri_decode(&input(ctx, args, name)?, component).map_err(|_| malformed(name))?;
    Ok(Value::string(JsString::from_utf16_units(
        &out,
        ctx.heap_mut(),
    )?))
}

pub(crate) fn escape(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let out = legacy_escape(&input(ctx, args, "escape")?);
    Ok(Value::string(JsString::from_str(&out, ctx.heap_mut())?))
}

pub(crate) fn unescape(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let out = legacy_unescape(&input(ctx, args, "unescape")?);
    Ok(Value::string(JsString::from_utf16_units(
        &out,
        ctx.heap_mut(),
    )?))
}

const HEX: &[u8] = b"0123456789ABCDEF";

/// §B.2.1.1 `escape(string)` — emit ASCII alphanumerics plus the
/// static "unencoded" set verbatim. Anything else turns into
/// `%XX` (single-byte code points) or `%uXXXX` (everything else).
fn legacy_escape(units: &[u16]) -> String {
    fn is_unescaped(c: u16) -> bool {
        if c < 128 {
            let b = c as u8;
            b.is_ascii_alphanumeric() || matches!(b, b'@' | b'*' | b'_' | b'+' | b'-' | b'.' | b'/')
        } else {
            false
        }
    }
    let mut out = String::with_capacity(units.len());
    for &c in units {
        if is_unescaped(c) {
            out.push(c as u8 as char);
        } else if c < 256 {
            out.push('%');
            out.push(HEX[(c >> 4) as usize] as char);
            out.push(HEX[(c & 0x0F) as usize] as char);
        } else {
            out.push('%');
            out.push('u');
            out.push(HEX[((c >> 12) & 0x0F) as usize] as char);
            out.push(HEX[((c >> 8) & 0x0F) as usize] as char);
            out.push(HEX[((c >> 4) & 0x0F) as usize] as char);
            out.push(HEX[(c & 0x0F) as usize] as char);
        }
    }
    out
}

/// §B.2.1.2 `unescape(string)` — invert `legacy_escape`. Walks
/// the code-unit buffer once; copies any code unit that isn't part
/// of a well-formed `%XX` or `%uXXXX` escape verbatim. Malformed
/// escapes are preserved literally (spec quirk — `%G` stays `%G`).
fn legacy_unescape(units: &[u16]) -> Vec<u16> {
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        if units[i] == b'%' as u16 {
            if i + 5 < units.len()
                && units[i + 1] == b'u' as u16
                && let (Some(a), Some(b), Some(c), Some(d)) = (
                    hex_digit(units[i + 2]),
                    hex_digit(units[i + 3]),
                    hex_digit(units[i + 4]),
                    hex_digit(units[i + 5]),
                )
            {
                out.push((a << 12) | (b << 8) | (c << 4) | d);
                i += 6;
                continue;
            }
            if i + 2 < units.len()
                && let (Some(hi), Some(lo)) = (hex_digit(units[i + 1]), hex_digit(units[i + 2]))
            {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(units[i]);
        i += 1;
    }
    out
}

fn is_reserved(b: u8) -> bool {
    matches!(
        b,
        b';' | b'/' | b'?' | b':' | b'@' | b'&' | b'=' | b'+' | b'$' | b',' | b'#'
    )
}

/// §19.2.6.5 Encode rejects lone surrogates and percent-escapes UTF-8 bytes.
fn uri_encode(units: &[u16], component: bool) -> Result<String, VmError> {
    let mut out = String::with_capacity(units.len());
    for scalar in char::decode_utf16(units.iter().copied()) {
        let ch = scalar.map_err(|_| VmError::URIError)?;
        if ch.is_ascii_alphanumeric()
            || matches!(ch, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')')
            || (!component && ch.is_ascii() && is_reserved(ch as u8))
        {
            out.push(ch);
            continue;
        }
        let mut buf = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buf);
        for b in encoded.bytes() {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    Ok(out)
}

/// §19.2.6.7 Decode — inverse of [`uri_encode`]. Walks the input's
/// UTF-16 code units (so a lone surrogate that isn't part of a `%XX`
/// escape passes through unchanged) and emits UTF-16. Each `%XX`
/// escape contributes one octet; the octet stream is decoded as
/// well-formed UTF-8, rejecting overlong forms, encoded surrogates,
/// and truncated sequences with a `URIError`. When `component` is
/// false (`decodeURI`), a decoded octet whose code point is in the
/// reserved set `;/?:@&=+$,#` keeps its original `%XX` spelling
/// instead of being decoded.
fn uri_decode(units: &[u16], component: bool) -> Result<Vec<u16>, VmError> {
    // Read the two hex digits following a `%` at `units[at]`, returning
    // the decoded octet. Malformed / truncated escapes are URIErrors.
    fn escaped_octet(units: &[u16], at: usize) -> Result<u8, VmError> {
        let hi = units
            .get(at + 1)
            .copied()
            .and_then(hex_digit)
            .ok_or(VmError::URIError)?;
        let lo = units
            .get(at + 2)
            .copied()
            .and_then(hex_digit)
            .ok_or(VmError::URIError)?;
        Ok(((hi << 4) | lo) as u8)
    }

    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let len = units.len();
    let mut k = 0;
    while k < len {
        let c = units[k];
        if c != b'%' as u16 {
            out.push(c);
            k += 1;
            continue;
        }
        let start = k;
        let b = escaped_octet(units, k)?;
        k += 3;
        if b & 0x80 == 0 {
            // Single octet. decodeURI keeps reserved characters encoded.
            if !component && is_reserved(b) {
                out.extend_from_slice(&units[start..start + 3]);
            } else {
                out.push(b as u16);
            }
            continue;
        }
        // Multi-octet UTF-8: the leading byte's high-one run gives the
        // sequence length (2..=4); 0b10xxxxxx or >4 is malformed.
        let n = match b {
            0b1100_0000..=0b1101_1111 => 2,
            0b1110_0000..=0b1110_1111 => 3,
            0b1111_0000..=0b1111_0111 => 4,
            _ => return Err(VmError::URIError),
        };
        let mut cp: u32 = (b & (0x7F >> n)) as u32;
        for _ in 1..n {
            if units.get(k).copied() != Some(b'%' as u16) {
                return Err(VmError::URIError);
            }
            let cont = escaped_octet(units, k)?;
            if cont & 0xC0 != 0x80 {
                return Err(VmError::URIError);
            }
            cp = (cp << 6) | (cont & 0x3F) as u32;
            k += 3;
        }
        // Reject overlong encodings, out-of-range, and encoded surrogates.
        let min = [0, 0, 0x80, 0x800, 0x1_0000][n];
        if cp < min || cp > 0x10_FFFF || (0xD800..=0xDFFF).contains(&cp) {
            return Err(VmError::URIError);
        }
        if cp <= 0xFFFF {
            out.push(cp as u16);
        } else {
            let v = cp - 0x1_0000;
            out.push((0xD800 + (v >> 10)) as u16);
            out.push((0xDC00 + (v & 0x3FF)) as u16);
        }
    }
    Ok(out)
}

fn hex_digit(unit: u16) -> Option<u16> {
    let b = u8::try_from(unit).ok()?;
    Some(u16::from(match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => return None,
    }))
}
