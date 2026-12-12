//! Standard Web-platform function globals: `atob`, `btoa`,
//! `structuredClone`, `fetch`, plus the JS-implemented class globals in
//! the static bootstrap bundle (Event/EventTarget/DOMException/TextEncoder/Decoder/
//! AbortController/AbortSignal/MessageEvent/…).
//!
//! These belong to the Web platform (not Node), so they live here and are
//! installed for every runtime that enables Web APIs. `atob`/`btoa`,
//! `navigator`, the native in-realm `structuredClone`
//! plus Streams compression codec, and the native CSPRNG/digest backing
//! for `crypto` (see [`crate::crypto`]) are implemented. `fetch()` is a JS
//! shim over the private `__nativeFetch` transport (see [`crate::fetch_ext`]).
//! `queueMicrotask` is installed by core VM bootstrap and retains its identity
//! when Web APIs are enabled.
//!
//! # Contents
//! - Native Web globals and the private transport/codec helpers used by JS shims.
//! - Per-run Web services and eager rejection reporting.
//!
//! # Invariants
//! - Core scheduling globals keep the callable installed by VM bootstrap.
//! - Native globals enter through the runtime extension installer boundary.
//!
//! # See also
//! - [`web_globals_installer`] registers the opt-in Web surface.

use otter_runtime::ValueWindow;
use otter_runtime::{
    OtterError, RuntimeExtensionContext, RuntimeExtensionInstaller, RuntimeNativeCall,
    RuntimeNativeCtx as NativeCtx, RuntimeNativeError as NativeError,
    RuntimeNumberValue as NumberValue, RuntimeValue as Value, SourceInput, runtime_arg_to_string,
    runtime_string_value, runtime_type_error,
};

/// Installer for the Web function globals. Registered by `with_web_apis`.
#[must_use]
pub fn web_globals_installer() -> RuntimeExtensionInstaller {
    RuntimeExtensionInstaller::new(install).with_run_services(install_run_services)
}

fn install(runtime: &mut RuntimeExtensionContext<'_>) -> Result<(), OtterError> {
    runtime.install_native_global("atob", 1, atob)?;
    runtime.install_native_global("btoa", 1, btoa)?;
    runtime.install_native_global("structuredClone", 1, structured_clone)?;
    // `fetch()` itself is the JS shim in `web_fetch.js`; it normalizes its
    // arguments and calls this private native transport member, which the shim
    // consumes and deletes. The run's transport, with its complete immutable
    // capability evaluator, is a host service that checks the initial URL plus
    // every redirect.
    runtime.install_native_global_call(
        "__nativeFetch",
        5,
        RuntimeNativeCall::Static(native_fetch),
    )?;
    runtime.install_native_global("__otterEncodeUtf8", 1, crate::text_encoder::encode)?;
    runtime.install_native_global("__otterEncodeIntoUtf8", 2, crate::text_encoder::encode_into)?;
    runtime.install_native_global("__otterStreamCodec", 3, stream_codec)?;
    runtime.install_native_global("__otterDecodeUtf8", 2, crate::text_encoding::decode_utf8)?;
    // The VM offers every `"use asm"` function to this hook before running
    // its body.
    runtime.install_native_global("__otterAsmLink", 5, crate::wasm::asm::link_native)?;
    // The `performance` clock: the bootstrap consumes and deletes both.
    runtime.install_native_global("__otterPerformanceNow", 0, performance_now)?;
    runtime.install_native_global("__otterPerformanceTimeOrigin", 0, performance_time_origin)?;
    install_navigator(runtime)?;
    install_self(runtime)?;
    install_promise_rejection_handling(runtime)?;
    Ok(())
}

/// Install the global unhandled-rejection surface (HTML
/// §handler-onunhandledrejection).
///
/// Otter's global object is not a Window/Worker EventTarget, so the
/// `unhandledrejection` / `rejectionhandled` / `error` handler IDL attributes
/// are exposed as plain settable ([Replaceable]-equivalent) globals rather than
/// through `addEventListener`. They and the VM-invoked reporter are installed
/// **eagerly** — the on* attributes must be assignable before any Web global is
/// touched, and the reporter must exist whenever the VM's
/// HostPromiseRejectionTracker checkpoint runs. Its `PromiseRejectionEvent` and
/// `reportError` references resolve when invoked, after the complete Web bundle
/// has installed those globals.
fn install_promise_rejection_handling(
    runtime: &mut RuntimeExtensionContext<'_>,
) -> Result<(), OtterError> {
    // `handled` is false for the `unhandledrejection` notification and true for
    // the follow-up `rejectionhandled`. Defensive throughout: a throwing
    // handler must never abort the microtask drain the VM invokes this from.
    let shim = "\
        (function (g) {\n\
          function replaceable(name) {\n\
            Object.defineProperty(g, name, {\n\
              value: null, writable: true, enumerable: false, configurable: true,\n\
            });\n\
          }\n\
          replaceable('onunhandledrejection');\n\
          replaceable('onrejectionhandled');\n\
          replaceable('onerror');\n\
          // A reporter already here belongs to a layer with its own answer for\n\
          // a rejection nobody claimed — Node's `process` has one. The event is\n\
          // dispatched first either way, because a handler may claim the\n\
          // rejection by preventing it; what is left goes to that layer, and\n\
          // where there is none it is reported here.\n\
          var previous = typeof g.__otterFirePromiseRejection === 'function' ?\n\
            g.__otterFirePromiseRejection : null;\n\
          var fire = function (promise, reason, handled) {\n\
            var type = handled ? 'rejectionhandled' : 'unhandledrejection';\n\
            var event;\n\
            try {\n\
              event = new g.PromiseRejectionEvent(type, {\n\
                promise: promise, reason: reason, cancelable: !handled,\n\
              });\n\
            } catch (_) { event = null; }\n\
            if (event !== null) {\n\
              var handler = g['on' + type];\n\
              if (typeof handler === 'function') {\n\
                try { handler.call(g, event); }\n\
                catch (e) { try { g.reportError(e); } catch (_) {} }\n\
              }\n\
            }\n\
            if (!handled && event !== null && event.defaultPrevented) return;\n\
            if (previous !== null) { previous(promise, reason, handled); return; }\n\
            if (!handled) { try { g.reportError(reason); } catch (_) {} }\n\
          };\n\
          Object.defineProperty(g, '__otterFirePromiseRejection', {\n\
            value: fire, writable: true, enumerable: false, configurable: true,\n\
          });\n\
        })(globalThis);";
    runtime
        .install_script(SourceInput::from_javascript(shim))
        .map_err(|err| OtterError::Internal {
            code: "WEB_REJECTION_INSTALL".to_string(),
            message: format!("promise-rejection surface install failed: {err}"),
        })?;
    Ok(())
}

/// Install the `self` global (HTML §dom-self). Otter has no Window/Worker
/// split, so `self` always resolves to `globalThis`. Modelled as a replaceable
/// accessor (`[Replaceable]`): reading returns the global object, and assigning
/// shadows it with a data property, matching platform semantics. Installed
/// eagerly (not lazily) so `self` is present before any Web class is touched.
fn install_self(runtime: &mut RuntimeExtensionContext<'_>) -> Result<(), OtterError> {
    let shim = "Object.defineProperty(globalThis, 'self', {\n\
          get() { return globalThis; },\n\
          set(value) {\n\
            Object.defineProperty(globalThis, 'self', {\n\
              value, writable: true, enumerable: true, configurable: true,\n\
            });\n\
          },\n\
          enumerable: true,\n\
          configurable: true,\n\
        });";
    runtime
        .install_script(SourceInput::from_javascript(shim))
        .map_err(|err| OtterError::Internal {
            code: "WEB_SELF_INSTALL".to_string(),
            message: format!("self install failed: {err}"),
        })?;
    Ok(())
}

/// Install the `navigator` global (WinterTC Minimum Common API): a plain
/// object exposing `userAgent` with the engine name and crate version.
/// Defined writable + configurable to match the WebIDL `[Replaceable]`
/// attribute shape, and non-enumerable like the other Web globals.
fn install_navigator(runtime: &mut RuntimeExtensionContext<'_>) -> Result<(), OtterError> {
    let shim = format!(
        "Object.defineProperty(globalThis, 'navigator', {{\n\
           value: {{ userAgent: 'Otter/{version}' }},\n\
           writable: true,\n\
           enumerable: false,\n\
           configurable: true,\n\
         }});",
        version = env!("CARGO_PKG_VERSION"),
    );
    runtime
        .install_script(SourceInput::from_javascript(shim))
        .map_err(|err| OtterError::Internal {
            code: "WEB_NAVIGATOR_INSTALL".to_string(),
            message: format!("navigator install failed: {err}"),
        })?;
    Ok(())
}

const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_value(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// `btoa(data)` — base64-encode a binary (latin1) string. §8.3 HTML.
fn btoa(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let input = runtime_arg_to_string(args, 0, ctx.heap());
    let mut bytes = Vec::with_capacity(input.len());
    for ch in input.chars() {
        let cp = ch as u32;
        if cp > 0xff {
            return Err(runtime_type_error(
                "btoa",
                "string contains characters outside the Latin1 range",
            ));
        }
        bytes.push(cp as u8);
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(B64[(b0 >> 2) as usize] as char);
        out.push(B64[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[(b2 & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    runtime_string_value(ctx, &out)
}

/// `atob(data)` — base64-decode to a binary (latin1) string. §8.3 HTML.
fn atob(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let input = runtime_arg_to_string(args, 0, ctx.heap());
    let filtered: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .collect();
    let mut out = String::new();
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for c in filtered {
        let Some(v) = b64_value(c) else {
            return Err(runtime_type_error("atob", "invalid base64 character"));
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8 as char);
        }
    }
    runtime_string_value(ctx, &out)
}

fn structured_clone(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let value = args.first().copied().unwrap_or_else(Value::undefined);
    let options = args.get(1).copied().unwrap_or_else(Value::undefined);
    otter_runtime::web_structured_clone::structured_clone_with_options(ctx, value, options)
}

/// Native deflate/gzip codec backing `CompressionStream`/`DecompressionStream`.
/// Args: `(format: string, data: Uint8Array|ArrayBuffer, decompress: boolean)`;
/// returns a `Uint8Array`.
fn stream_codec(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    use std::io::{Read, Write};

    let format = runtime_arg_to_string(args, 0, ctx.heap());
    let decompress = args.get(2).and_then(|v| v.as_boolean()).unwrap_or(false);
    let data = args.get(1).copied().unwrap_or_else(Value::undefined);
    let input: Vec<u8> = if let Some(ta) = data.as_typed_array(ctx.heap()) {
        let off = ta.byte_offset(ctx.heap());
        let len = ta.byte_length(ctx.heap());
        ta.buffer(ctx.heap())
            .with_bytes(ctx.heap(), |b| b.get(off..off + len).map(<[u8]>::to_vec))
            .unwrap_or_default()
    } else if let Some(buf) = data.as_array_buffer() {
        buf.with_bytes(ctx.heap(), |b| b.to_vec())
    } else {
        return Err(runtime_type_error(
            "CompressionStream",
            "chunk must be a BufferSource",
        ));
    };

    let out = if decompress {
        let mut buf = Vec::new();
        let res = match format.as_str() {
            "gzip" => flate2::read::GzDecoder::new(&input[..]).read_to_end(&mut buf),
            "deflate" => flate2::read::ZlibDecoder::new(&input[..]).read_to_end(&mut buf),
            "deflate-raw" => flate2::read::DeflateDecoder::new(&input[..]).read_to_end(&mut buf),
            other => {
                return Err(runtime_type_error(
                    "DecompressionStream",
                    format!("unsupported format '{other}'"),
                ));
            }
        };
        res.map_err(|e| runtime_type_error("DecompressionStream", e.to_string()))?;
        buf
    } else {
        let level = flate2::Compression::default();
        let res: std::io::Result<Vec<u8>> = match format.as_str() {
            "gzip" => {
                let mut e = flate2::write::GzEncoder::new(Vec::new(), level);
                e.write_all(&input).and_then(|()| e.finish())
            }
            "deflate" => {
                let mut e = flate2::write::ZlibEncoder::new(Vec::new(), level);
                e.write_all(&input).and_then(|()| e.finish())
            }
            "deflate-raw" => {
                let mut e = flate2::write::DeflateEncoder::new(Vec::new(), level);
                e.write_all(&input).and_then(|()| e.finish())
            }
            other => {
                return Err(runtime_type_error(
                    "CompressionStream",
                    format!("unsupported format '{other}'"),
                ));
            }
        };
        res.map_err(|e| runtime_type_error("CompressionStream", e.to_string()))?
    };

    let buffer = ctx
        .array_buffer_from_bytes(out)
        .map_err(|e| runtime_type_error("CompressionStream", e.to_string()))?;
    let ctor = ctx
        .global_value("Uint8Array")
        .ok_or_else(|| runtime_type_error("CompressionStream", "Uint8Array is unavailable"))?;
    ctx.construct(ctor, ValueWindow::from(&[Value::array_buffer(buffer)]))
}

/// `__nativeFetch` over this run's capability-bound transport.
fn native_fetch(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let transport = ctx
        .host_service::<otter_runtime::web_fetch_host::FetchTransport>()
        .ok_or_else(|| NativeError::TypeError {
            name: "fetch",
            reason: "the fetch transport is not installed".to_string(),
        })?;
    crate::fetch_ext::native_fetch(ctx, args, &transport)
}

/// The origin `performance` measures from: when this run began, as a
/// monotonic instant and as milliseconds since the epoch.
#[derive(Clone, Copy)]
struct PerformanceClock {
    origin: std::time::Instant,
    origin_epoch_ms: f64,
}

impl PerformanceClock {
    fn starting_now() -> Self {
        let since_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            origin: std::time::Instant::now(),
            origin_epoch_ms: since_epoch.as_secs_f64() * 1000.0,
        }
    }
}

fn performance_clock(ctx: &NativeCtx<'_>) -> Result<PerformanceClock, NativeError> {
    ctx.host_service::<PerformanceClock>()
        .ok_or_else(|| runtime_type_error("performance", "the clock is not installed"))
}

/// `performance.now()`: milliseconds since this run's origin.
fn performance_now(ctx: &mut NativeCtx<'_>, _args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let clock = performance_clock(ctx)?;
    Ok(Value::number(NumberValue::from_f64(
        clock.origin.elapsed().as_secs_f64() * 1000.0,
    )))
}

/// `performance.timeOrigin`: this run's origin in milliseconds since the epoch.
fn performance_time_origin(
    ctx: &mut NativeCtx<'_>,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let clock = performance_clock(ctx)?;
    Ok(Value::number(NumberValue::from_f64(clock.origin_epoch_ms)))
}

/// This run's host services: the fetch transport bound to its capability
/// policy, the `performance` clock, and the WebAssembly realm payloads a
/// restore severed.
fn install_run_services(runtime: &mut RuntimeExtensionContext<'_>) -> Result<(), OtterError> {
    let transport = otter_runtime::web_fetch_host::FetchTransport::new(
        runtime.capability_evaluator(),
        format!("Otter/{}", env!("CARGO_PKG_VERSION")),
    );
    runtime.insert_host_service(transport);
    runtime.insert_host_service(PerformanceClock::starting_now());
    crate::wasm::restore_run_state(runtime)
}
