//! The marshalling context: a borrowed view over a native call.
//!
//! [`MarshalCx`] bundles the two things every conversion needs — the
//! call's [`crate::NativeScope`] — and
//! exposes the marshalling primitives on top of them: scoped value
//! creation, spec coercions, binary builders, promise builders, host
//! data access, and callable re-entry. [`super::FromJs`] /
//! [`super::IntoJs`] implementations and generated binding glue see
//! this type; they never touch the interpreter directly.
//!
//! # Contents
//! - [`MarshalCx`] — construction ([`MarshalCx::new`]) + primitives.
//!
//! # Invariants
//! - Every JS value this type hands out or accepts is a
//!   [`Local`] handle parked in the ambient scope; raw
//!   [`Value`]s appear only at the [`MarshalCx::park`] /
//!   [`MarshalCx::escape`] boundary.
//! - Callable re-entry accepts the call's optional source. Bytecode callees
//!   resolve their own defining chunk; native-only callbacks retain no source.
//! - Coercion algorithms that require admitted bytecode metadata retain their
//!   explicit source domain; this module does not manufacture an ambient one.
//!
//! # See also
//! - [`crate::runtime_cx`] — the underlying native call context.
//! - [`super::scoped_ext`] — the interpreter builders wrapped here.

use crate::binary::typed_array::TypedArrayKind;
use crate::handles::{HandleScope, Local};
use crate::{ExecutionContext, NativeCtx, NativeScope, Value, VmError};

use super::error::JsError;

/// Borrowed conversion context over one [`NativeScope`].
///
/// `'rt` is the mutator turn, `'cx` the borrow of the native context,
/// `'s` the ambient handle scope every minted handle is pinned to.
pub struct MarshalCx<'rt, 'cx, 's> {
    ctx: &'cx mut NativeCtx<'rt>,
    scope: &'s HandleScope,
}

impl<'rt, 's> MarshalCx<'rt, 's, 's> {
    /// Consume one native scope and expose its typed conversion surface.
    #[must_use]
    pub fn new(scope: NativeScope<'s, 'rt>) -> Self {
        let (ctx, token) = scope.into_parts();
        Self { ctx, scope: token }
    }
}

impl<'rt, 'cx, 's> MarshalCx<'rt, 'cx, 's> {
    /// Borrow the underlying native context (the manual escape hatch).
    pub fn ctx(&mut self) -> &mut NativeCtx<'rt> {
        self.ctx
    }

    /// Borrow the GC heap immutably (non-allocating reads).
    #[must_use]
    pub fn heap(&self) -> &otter_gc::GcHeap {
        self.ctx.heap()
    }

    /// Borrow the GC heap mutably.
    #[must_use]
    pub fn heap_mut(&mut self) -> &mut otter_gc::GcHeap {
        self.ctx.heap_mut()
    }

    fn interp(&mut self) -> &mut crate::Interpreter {
        self.ctx.interp_mut()
    }

    fn context(&self) -> Option<&'rt ExecutionContext> {
        self.ctx.context_ref()
    }

    fn vm_err(&mut self, err: VmError) -> JsError {
        JsError::from_vm(self.ctx.interp_mut(), err)
    }

    // ---- parking and reading ------------------------------------------------

    /// Park an incoming raw `Value` (an argument, a receiver) in the
    /// scope. Do this before the first allocation.
    #[must_use]
    pub fn park(&mut self, value: Value) -> Local<'s> {
        let scope = self.scope;
        self.interp().scoped_value(scope, value)
    }

    /// Read the current raw `Value` behind a handle for immediate
    /// hand-off (a return to the VM, a store into a rooted object).
    /// Valid only until the next allocation.
    #[must_use]
    pub fn escape(&self, v: Local<'_>) -> Value {
        self.ctx.cx.interp.escape_scoped(v)
    }

    /// Whether the handle currently holds `undefined`.
    #[must_use]
    pub fn is_undefined(&self, v: Local<'_>) -> bool {
        self.ctx.cx.interp.escape_scoped(v).is_undefined()
    }

    /// Whether the handle currently holds `null`.
    #[must_use]
    pub fn is_null(&self, v: Local<'_>) -> bool {
        self.ctx.cx.interp.escape_scoped(v).is_null()
    }

    /// Whether the handle currently holds `undefined` or `null`.
    #[must_use]
    pub fn is_nullish(&self, v: Local<'_>) -> bool {
        let raw = self.ctx.cx.interp.escape_scoped(v);
        raw.is_undefined() || raw.is_null()
    }

    /// Whether the handle currently holds an ordinary object.
    #[must_use]
    pub fn is_object(&self, v: Local<'_>) -> bool {
        self.ctx.cx.interp.escape_scoped(v).as_object().is_some()
    }

    /// Non-coercing number read.
    #[must_use]
    pub fn as_f64(&self, v: Local<'_>) -> Option<f64> {
        self.ctx.cx.interp.escape_scoped(v).as_f64()
    }

    /// Non-coercing string read (lossy Rust rendering).
    #[must_use]
    pub fn as_string_lossy(&self, v: Local<'_>) -> Option<String> {
        let raw = self.ctx.cx.interp.escape_scoped(v);
        raw.as_string(self.ctx.heap())
            .map(|s| s.to_lossy_string(self.ctx.heap()))
    }

    // ---- creation -----------------------------------------------------------

    /// Park the `undefined` immediate.
    #[must_use]
    pub fn undefined(&mut self) -> Local<'s> {
        let scope = self.scope;
        self.interp().scoped_undefined(scope)
    }

    /// Park the `null` immediate.
    #[must_use]
    pub fn null(&mut self) -> Local<'s> {
        let scope = self.scope;
        self.interp().scoped_null(scope)
    }

    /// Park a number immediate.
    #[must_use]
    pub fn number(&mut self, n: f64) -> Local<'s> {
        let scope = self.scope;
        self.interp().scoped_number(scope, n)
    }

    /// Park a boolean immediate.
    #[must_use]
    pub fn boolean(&mut self, b: bool) -> Local<'s> {
        let scope = self.scope;
        self.interp().scoped_boolean(scope, b)
    }

    /// Allocate and park an already-classified native call target. Static
    /// bindings should normally use generated specs; dynamic adapters such as
    /// WebAssembly exports use this explicit terminal constructor.
    pub fn native_call(
        &mut self,
        name: &'static str,
        length: u8,
        call: crate::NativeCall,
    ) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        let value = match self.interp().native_function_from_call_host_rooted(
            name,
            length,
            call,
            &mut [],
            &mut [],
        ) {
            Ok(value) => value,
            Err(error) => return Err(self.vm_err(VmError::from(error))),
        };
        Ok(self.interp().scoped_value(scope, value))
    }

    /// [`Self::native_call`] whose body receives `captures`, traced for the
    /// callable's lifetime, as its third argument.
    pub fn native_call_capturing(
        &mut self,
        name: &'static str,
        length: u8,
        call: crate::NativeCall,
        captures: &[Local<'_>],
    ) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        let captures: smallvec::SmallVec<[Value; 4]> = captures
            .iter()
            .map(|capture| self.ctx.cx.interp.escape_scoped(*capture))
            .collect();
        let value = match self
            .interp()
            .native_function_capturing_host_rooted(name, length, call, captures)
        {
            Ok(value) => value,
            Err(error) => return Err(self.vm_err(VmError::from(error))),
        };
        Ok(self.interp().scoped_value(scope, value))
    }

    /// Park a `BigInt` immediate built from a signed 64-bit integer. Unlike
    /// [`Self::number`], this preserves the full 64-bit range — the
    /// marshalling the WebAssembly spec mandates for `i64` values, which map to
    /// JS `BigInt` rather than a lossy `Number`.
    pub fn bigint_i64(&mut self, n: i64) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        self.interp()
            .scoped_bigint_i64(scope, n)
            .map_err(|err| self.vm_err(err))
    }

    /// Truncate a JS `BigInt` to a signed 64-bit integer with wraparound
    /// (`BigInt.asIntN(64, v)` semantics) — the inverse of [`Self::bigint_i64`]
    /// used to lower a JS `BigInt` into a WebAssembly `i64` argument. Returns
    /// `None` when `value` is not a `BigInt`.
    #[must_use]
    pub fn i64_from_bigint(&self, value: crate::Value) -> Option<i64> {
        let bigint = value.as_big_int()?;
        Some(bigint.to_i64_wrapping(self.heap()))
    }

    /// Allocate a JS string from UTF-8 text.
    pub fn string(&mut self, text: &str) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        self.interp()
            .scoped_string(scope, text)
            .map_err(|err| self.vm_err(err))
    }

    /// Allocate a JS string from WTF-16 code units (lone surrogates
    /// preserved).
    pub fn string_from_units(&mut self, units: &[u16]) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        let interp = self.ctx.interp_mut();
        let string = crate::string::JsString::from_utf16_units(units, interp.gc_heap_mut())
            .map_err(VmError::from);
        match string {
            Ok(string) => Ok(interp.scoped_value(scope, Value::string(string))),
            Err(err) => Err(self.vm_err(err)),
        }
    }

    /// Allocate an ordinary object (`%Object.prototype%`).
    pub fn object(&mut self) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        self.interp()
            .scoped_object(scope)
            .map_err(|err| self.vm_err(err))
    }

    /// Allocate an array of `len` holes.
    pub fn array(&mut self, len: usize) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        self.interp()
            .scoped_array(scope, len)
            .map_err(|err| self.vm_err(err))
    }

    /// Root the active realm's `globalThis` object.
    #[must_use]
    pub fn global_this(&mut self) -> Local<'s> {
        let global = *self.ctx.cx.interp.global_this();
        let scope = self.scope;
        self.interp().scoped_value(scope, Value::object(global))
    }

    /// Allocate a fixed-length `ArrayBuffer` owning `bytes`.
    pub fn array_buffer_from_bytes(&mut self, bytes: Vec<u8>) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        self.interp()
            .scoped_array_buffer_from_bytes(scope, bytes)
            .map_err(|err| self.vm_err(err))
    }

    /// Allocate a typed array of `kind` over a fresh buffer owning
    /// `bytes` (`bytes.len()` must be a multiple of the element width).
    pub fn typed_array_from_bytes(
        &mut self,
        kind: TypedArrayKind,
        bytes: Vec<u8>,
    ) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        self.interp()
            .scoped_typed_array_from_bytes(scope, kind, bytes)
            .map_err(|err| self.vm_err(err))
    }

    /// Allocate a `Uint8Array` over a fresh buffer owning `bytes`.
    pub fn uint8_array_from_bytes(&mut self, bytes: Vec<u8>) -> Result<Local<'s>, JsError> {
        self.typed_array_from_bytes(TypedArrayKind::Uint8, bytes)
    }

    /// Borrow the live byte range of a Uint8Array for a synchronous write.
    /// Detached or out-of-bounds views expose an empty slice. The callback
    /// cannot reenter the VM or keep the backing store after it returns.
    pub fn with_uint8_array_mut<R>(
        &mut self,
        value: Local<'_>,
        write: impl FnOnce(&mut [u8]) -> R,
    ) -> Option<R> {
        let view = self.escape(value).as_typed_array(self.heap())?;
        if view.kind() != TypedArrayKind::Uint8 {
            return None;
        }
        let buffer = view.buffer(self.heap());
        let offset = view.byte_offset(self.heap());
        let len = view.byte_length(self.heap());
        Some(buffer.with_bytes_mut(self.heap_mut(), |bytes| {
            write(bytes.get_mut(offset..offset + len).unwrap_or(&mut []))
        }))
    }

    /// Materialize one binding failure through the VM's intrinsic error owner.
    /// No global constructor is read or invoked. User throws keep their exact
    /// rooted value; structural/control or materialization OOM returns Err.
    pub fn error_value(&mut self, error: JsError) -> Result<Local<'s>, JsError> {
        let context = self.context().cloned();
        let error = error.into_native("host completion");
        let value = self.ctx.with_turn_parts(|interp, stack| {
            crate::error_ops::native_error_to_throwable_with_stack(
                interp,
                stack,
                context.as_ref(),
                error,
            )
        });
        match value {
            Ok(value) => Ok(self.park(value)),
            Err(error) => Err(self.vm_err(error)),
        }
    }

    /// Allocate a pre-fulfilled promise carrying `value`.
    pub fn promise_fulfilled(&mut self, value: Local<'_>) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        self.interp()
            .scoped_promise_fulfilled(scope, value)
            .map_err(|err| self.vm_err(err))
    }

    /// Allocate a pre-rejected promise carrying `reason`.
    pub fn promise_rejected(&mut self, reason: Local<'_>) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        let context = self.context();
        self.interp()
            .scoped_promise_rejected(scope, reason, context)
            .map_err(|err| self.vm_err(err))
    }

    // ---- object access ------------------------------------------------------

    /// `obj[key]` as JavaScript reads it (§7.3.2 Get): along the prototype
    /// chain, running a getter it finds, and absent reads as `undefined`.
    /// WebIDL reads dictionary members and callback interfaces this way, so
    /// an import object whose `env` is a getter runs it, and what it throws
    /// is what the binding throws. With no execution context to run script
    /// in, the data properties alone answer.
    pub fn get(&mut self, obj: Local<'_>, key: &str) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        let Some(context) = self.context() else {
            return self
                .interp()
                .scoped_get(scope, obj, key)
                .map_err(|err| self.vm_err(err));
        };
        let receiver = self.escape(obj);
        if receiver.as_object().is_none() {
            return self
                .interp()
                .scoped_get(scope, obj, key)
                .map_err(|err| self.vm_err(err));
        }
        // No allocation between reading the receiver out of its handle and
        // the getter path rooting it.
        let value = self
            .ctx
            .with_turn_parts(|interp, stack| interp.get_property(stack, context, receiver, key));
        match value {
            Ok(value) => Ok(self.park(value)),
            Err(err) => Err(JsError::from_native(
                err.into_native(self.ctx.interp_mut(), "marshal"),
            )),
        }
    }

    /// Side-effect-free `obj[key]` on an ordinary object: the data value
    /// found along the prototype chain, `undefined` for an accessor, `None`
    /// when absent or when `obj` is not an ordinary object. Never runs
    /// JavaScript.
    pub fn data_property(&mut self, obj: Local<'_>, key: &str) -> Option<Local<'s>> {
        let object = self.ctx.cx.interp.escape_scoped(obj).as_object()?;
        let value = crate::object::get(object, self.heap(), key)?;
        Some(self.park(value))
    }

    /// Write `value` to property `key` on the object handle `obj`.
    pub fn set(&mut self, obj: Local<'_>, key: &str, value: Local<'_>) -> Result<(), JsError> {
        let scope = self.scope;
        self.interp()
            .scoped_set(scope, obj, key, value)
            .map_err(|err| self.vm_err(err))
    }

    /// Set the ordinary object's prototype through scoped handles. `None`
    /// installs a null prototype. Invalid or rejected transitions and actual
    /// allocation failures use the existing marshalling error boundary; both
    /// handles stay collector-traced throughout the canonical transition.
    pub fn set_prototype(
        &mut self,
        object: Local<'_>,
        prototype: Option<Local<'_>>,
    ) -> Result<(), JsError> {
        let scope = self.scope;
        self.interp()
            .scoped_set_prototype(scope, object, prototype)
            .map_err(|err| self.vm_err(err))
    }

    /// Define a data property with explicit descriptor flags through rooted
    /// handles.
    pub fn define(
        &mut self,
        obj: Local<'_>,
        key: &str,
        value: Local<'_>,
        flags: crate::object::PropertyFlags,
    ) -> Result<(), JsError> {
        let scope = self.scope;
        self.interp()
            .scoped_define_data(scope, obj, key, value, flags)
            .map_err(|err| self.vm_err(err))
    }

    /// Store `value` at array index `index` on the array handle `arr`.
    pub fn set_index(
        &mut self,
        arr: Local<'_>,
        index: usize,
        value: Local<'_>,
    ) -> Result<(), JsError> {
        let scope = self.scope;
        self.interp()
            .scoped_set_index(scope, arr, index, value)
            .map_err(|err| self.vm_err(err))
    }

    // ---- spec coercions -----------------------------------------------------

    /// §7.1.17 `ToString`, returning the lossy Rust rendering (lone
    /// surrogates replaced — USVString semantics). Objects re-enter
    /// user JS and need the call's execution context.
    pub fn to_string_spec(&mut self, v: Local<'_>) -> Result<String, JsError> {
        let value = self.ctx.cx.interp.escape_scoped(v);
        if crate::abstract_ops::is_primitive(&value) {
            let interp = self.ctx.interp_mut();
            return crate::coerce::primitive_to_string_lossy(interp, &value)
                .map_err(|err| self.vm_err(err));
        }
        let Some(context) = self.context() else {
            return Err(JsError::Type(
                "cannot coerce an object to a string without an execution context".to_string(),
            ));
        };
        let value = self.ctx.cx.interp.escape_scoped(v);
        let result = self
            .ctx
            .with_turn_parts(|interp, stack| interp.coerce_to_string(stack, context, &value));
        result
            .map_err(|err| JsError::from_native(err.into_native(self.ctx.interp_mut(), "marshal")))
    }

    /// §7.1.17 `ToString`, returning WTF-16 code units (lone
    /// surrogates preserved — DOMString semantics).
    pub fn to_string_units(&mut self, v: Local<'_>) -> Result<Vec<u16>, JsError> {
        let value = self.ctx.cx.interp.escape_scoped(v);
        if !crate::abstract_ops::is_primitive(&value) && self.context().is_none() {
            return Err(JsError::Type(
                "cannot coerce an object to a string without an execution context".to_string(),
            ));
        }
        let context = self.context();
        let value = self.ctx.cx.interp.escape_scoped(v);
        let string = self.ctx.with_turn_parts(|interp, stack| {
            crate::coerce::to_js_string_units(interp, stack, context, &value)
        });
        match string {
            Ok(units) => Ok(units),
            Err(err) => Err(JsError::from_native(
                err.into_native(self.ctx.interp_mut(), "marshal"),
            )),
        }
    }

    /// §7.1.4 `ToNumber`. Objects re-enter user JS and need the call's
    /// execution context.
    pub fn to_number_spec(&mut self, v: Local<'_>) -> Result<f64, JsError> {
        let value = self.ctx.cx.interp.escape_scoped(v);
        if crate::abstract_ops::is_primitive(&value) {
            let interp = self.ctx.interp_mut();
            return crate::coerce::primitive_to_number(interp, &value)
                .map(crate::number::NumberValue::as_f64)
                .map_err(|err| self.vm_err(err));
        }
        let Some(context) = self.context() else {
            return Err(JsError::Type(
                "cannot coerce an object to a number without an execution context".to_string(),
            ));
        };
        let value = self.ctx.cx.interp.escape_scoped(v);
        let result = self
            .ctx
            .with_turn_parts(|interp, stack| interp.coerce_to_number(stack, context, &value));
        result
            .map(crate::number::NumberValue::as_f64)
            .map_err(|err| JsError::from_native(err.into_native(self.ctx.interp_mut(), "marshal")))
    }

    /// §7.1.2 `ToBoolean` (never re-enters).
    #[must_use]
    pub fn to_boolean(&self, v: Local<'_>) -> bool {
        self.ctx
            .cx
            .interp
            .escape_scoped(v)
            .to_boolean(self.ctx.heap())
    }

    /// Copy the live byte range out of a `BufferSource` handle — an
    /// `ArrayBuffer` or any typed-array view. `None` when the handle
    /// holds neither; a detached buffer reads as empty.
    #[must_use]
    pub fn buffer_source_bytes(&self, v: Local<'_>) -> Option<Vec<u8>> {
        self.with_buffer_source_bytes(v, <[u8]>::to_vec)
    }

    /// Borrow only the live view range for a synchronous operation that
    /// cannot re-enter JavaScript or allocate on the VM heap.
    pub fn with_buffer_source_bytes<R>(
        &self,
        v: Local<'_>,
        use_bytes: impl FnOnce(&[u8]) -> R,
    ) -> Option<R> {
        let raw = self.ctx.cx.interp.escape_scoped(v);
        crate::runtime_cx::with_buffer_source_bytes(raw, self.ctx.heap(), use_bytes)
    }

    // ---- iteration / host data / callables ----------------------------------

    /// Drain an iterable (§7.4.13) and park every element in the
    /// scope. Observable iteration needs an active execution context.
    /// A context-free call accepts only plain dense array storage.
    pub fn iterate_to_handles(&mut self, v: Local<'_>) -> Result<Vec<Local<'s>>, JsError> {
        let context = self.context();
        let scope = self.scope;
        let handles = self.ctx.with_turn_parts(|interp, stack| {
            interp.scoped_iterate_to_handles(stack, scope, context, v)
        });
        handles
            .map_err(|err| JsError::from_native(err.into_native(self.ctx.interp_mut(), "marshal")))
    }

    /// Borrow the host data of a branded host object. Reports a
    /// `TypeError` when the handle is not an object, carries no host
    /// data, or the data is of an unrelated type. Declared-class
    /// instances resolve through their ancestry walk, so a base-class
    /// read succeeds on a subclass instance.
    pub fn with_host_data<T: std::any::Any, R>(
        &self,
        v: Local<'_>,
        f: impl FnOnce(&T) -> R,
    ) -> Result<R, JsError> {
        super::host_class::host_data_view::<T, R>(self, v, f)
    }

    /// Mutable counterpart of [`Self::with_host_data`].
    pub fn with_host_data_mut<T: std::any::Any, R>(
        &mut self,
        v: Local<'_>,
        f: impl FnOnce(&mut T) -> R,
    ) -> Result<R, JsError> {
        super::host_class::host_data_view_mut::<T, R>(self, v, f)
    }

    /// Whether the handle currently holds a callable value.
    #[must_use]
    pub fn is_callable(&mut self, v: Local<'_>) -> bool {
        let raw = self.ctx.cx.interp.escape_scoped(v);
        self.ctx.interp_mut().is_callable_runtime(&raw)
    }

    /// Synchronously invoke the callable handle `callee` with
    /// `this_value` and `args`, parking the completion value in the
    /// scope. Native-only callbacks need no source; bytecode callbacks resolve
    /// their own defining chunk through the canonical call owner.
    pub fn call(
        &mut self,
        callee: Local<'_>,
        this_value: Local<'_>,
        args: &[Local<'_>],
    ) -> Result<Local<'s>, JsError> {
        let scope = self.scope;
        // Re-resolve every handle through the arena immediately before the
        // call. `NativeCtx::call_owned` appends above this turn's activation
        // floor instead of opening a detached re-entry stack.
        let callee = self.ctx.cx.interp.escape_scoped(callee);
        let this_value = self.ctx.cx.interp.escape_scoped(this_value);
        let argv: smallvec::SmallVec<[Value; 8]> = args
            .iter()
            .map(|a| self.ctx.cx.interp.escape_scoped(*a))
            .collect();
        let result = self.ctx.call_owned(callee, this_value, argv);
        match result {
            Ok(value) => Ok(self.ctx.cx.interp.scoped_value(scope, value)),
            Err(err) => Err(JsError::from_native(err)),
        }
    }
}
