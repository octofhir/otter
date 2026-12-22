//! Borrow the direct runtime's default realm and its global data properties.
//!
//! # Contents
//! A default constructor, read-only context and global view, primitive writes and portable data snapshots.
//!
//! # Invariants
//! Views borrow the isolate and never expose GC handles. Reads run no getters
//! and return owned values. Writes materialize primitives inside a handle scope.
//!
//! # See also
//! [`Runtime::call_global`] and [`crate::RuntimeRealmContext`].

use crate::{CheckpointBindings, OtterError, Runtime, RuntimeGlobalValue, map_native_error};
use otter_vm::{Interpreter, NativeCallInfo, NativeCtx, Value, object};

/// A read-only borrow of the default JavaScript realm.
#[derive(Clone, Copy)]
pub struct RuntimeContext<'a> {
    pub(crate) runtime: &'a Runtime,
}

/// The actual global object, independent of the replaceable `globalThis` binding.
#[derive(Clone, Copy)]
pub struct RuntimeGlobalObject<'a> {
    pub(crate) runtime: &'a Runtime,
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Runtime {
    /// Construct a direct runtime with the default host policy.
    ///
    /// # Panics
    /// Panics if default initialization fails. For fallible construction
    /// use `Runtime::builder().build()?`.
    #[must_use]
    pub fn new() -> Self {
        Self::builder()
            .build()
            .expect("default runtime initialization failed")
    }

    /// Borrow the default realm without installing a second execution context.
    #[must_use]
    pub fn context(&self) -> RuntimeContext<'_> {
        RuntimeContext { runtime: self }
    }

    /// Define a writable, configurable, non-enumerable global data property.
    ///
    /// # Errors
    /// Returns an error on interruption, allocation failure or a protected key.
    pub fn define_global(
        &mut self,
        name: &str,
        value: impl Into<RuntimeGlobalValue>,
    ) -> Result<(), OtterError> {
        self.context().global_object()?;
        install(&mut self.interp, name, value.into())
    }
}

impl<'a> RuntimeContext<'a> {
    /// Access the realm's global object.
    ///
    /// # Errors
    /// Returns [`OtterError::Interrupted`] if cancellation was requested.
    pub fn global_object(&self) -> Result<RuntimeGlobalObject<'a>, OtterError> {
        if self.runtime.interrupt_handle().is_interrupted() {
            return Err(OtterError::Interrupted);
        }
        Ok(RuntimeGlobalObject {
            runtime: self.runtime,
        })
    }
}

impl RuntimeGlobalObject<'_> {
    /// Whether a literal key is present on the global object itself.
    #[must_use]
    pub fn has(&self, name: &str) -> bool {
        let interp = &self.runtime.interp;
        object::get_own_descriptor(*interp.global_this(), interp.gc_heap(), name).is_some()
    }

    /// Read a primitive own property. Missing keys return `None`. A stored
    /// JavaScript `undefined` returns `Some(RuntimeGlobalValue::Undefined)`.
    ///
    /// # Errors
    /// Rejects accessors, non-primitive values, symbols, BigInts and strings
    /// containing unpaired surrogates. No guest code runs during this read.
    pub fn get(&self, name: &str) -> Result<Option<RuntimeGlobalValue>, OtterError> {
        self.own(name)?
            .map(|v| primitive(v, self.runtime.interp.gc_heap()))
            .transpose()
    }

    fn own(&self, name: &str) -> Result<Option<Value>, OtterError> {
        let interp = &self.runtime.interp;
        match object::get_own_descriptor(*interp.global_this(), interp.gc_heap(), name)
            .map(|d| d.kind)
        {
            None => Ok(None),
            Some(object::DescriptorKind::Data { value }) => Ok(Some(value)),
            Some(_) => Err(OtterError::Usage {
                message: format!("global {name:?} is an accessor"),
            }),
        }
    }
}

fn primitive(v: Value, heap: &otter_gc::GcHeap) -> Result<RuntimeGlobalValue, OtterError> {
    use RuntimeGlobalValue as G;
    if v.is_undefined() {
        return Ok(G::Undefined);
    }
    if v.is_null() {
        return Ok(G::Null);
    }
    if let Some(b) = v.as_boolean() {
        return Ok(G::Boolean(b));
    }
    if let Some(n) = v.as_number() {
        return Ok(G::Number(n.as_f64()));
    }
    if let Some(s) = v.as_string(heap) {
        return String::from_utf16(&s.to_utf16_vec(heap))
            .map(G::String)
            .map_err(|_| OtterError::Usage {
                message: "unpaired surrogate in global string".into(),
            });
    }
    Err(OtterError::Usage {
        message: "expected a primitive global data value".into(),
    })
}

pub(super) fn install(
    interp: &mut Interpreter,
    name: &str,
    value: RuntimeGlobalValue,
) -> Result<(), OtterError> {
    NativeCtx::with_host_context(interp, NativeCallInfo::default_call(), None, |ctx| {
        ctx.scope(|mut scope| {
            let global = scope.global_this();
            let local = match value {
                RuntimeGlobalValue::Undefined => scope.undefined(),
                RuntimeGlobalValue::Null => scope.null(),
                RuntimeGlobalValue::Boolean(b) => scope.boolean(b),
                RuntimeGlobalValue::Number(n) => scope.number(n),
                RuntimeGlobalValue::String(s) => scope.string(&s)?,
            };
            scope.define(
                global,
                name,
                local,
                object::PropertyFlags::new(true, false, true),
            )
        })
    })
    .map_err(map_native_error)
}

fn snapshot_error(message: &'static str) -> OtterError {
    OtterError::Usage {
        message: message.into(),
    }
}

impl RuntimeGlobalObject<'_> {
    /// Export selected own data properties of an idle runtime. Plain records
    /// and arrays retain cycles and shared identity. No code or jobs travel.
    ///
    /// # Errors
    /// Rejects pending work, missing or duplicate names, unsupported values,
    /// cancellation and graphs exceeding the portable data limits.
    pub fn snapshot(&self, names: &[&str]) -> Result<Vec<u8>, OtterError> {
        self.snapshot_with_microtasks(names, &[])
    }

    /// Copy data, plain microtasks and chains of Promise handlers whose callees are
    /// named by own global data properties. The donor retains its queue.
    /// Drop it after a successful handoff to avoid duplicate effects.
    ///
    /// # Errors
    /// Rejects external work, unlisted callbacks, custom capabilities, async
    /// frames, non-default job realms and captured async contexts.
    pub fn snapshot_with_microtasks(
        &self,
        names: &[&str],
        callbacks: &[&str],
    ) -> Result<Vec<u8>, OtterError> {
        self.snapshot_with_async_frames(names, callbacks, &[])
    }

    /// Export explicitly named async frames, including loop iterations and waits on
    /// native Promises whose producers belong to the captured job graph.
    /// The bytes include function source text, arguments, frame data and up to
    /// 32 levels of lexical bindings. Restoring replaces those bindings in the target closures,
    /// including for other functions sharing their environment.
    /// Store privately and protect integrity before handing off.
    ///
    /// # Errors
    /// Rejects unsupported frames and all errors of [`Self::snapshot_with_microtasks`].
    pub fn snapshot_with_async_frames(
        &self,
        names: &[&str],
        callbacks: &[&str],
        resumes: &[&str],
    ) -> Result<Vec<u8>, OtterError> {
        self.snapshot_with_bindings(
            names,
            CheckpointBindings {
                callbacks,
                reactions: callbacks,
                resumes,
                ..Default::default()
            },
        )
    }

    /// Capture synchronous generators parked at yield or yield* sites. `names` selects
    /// global roots and `generator_functions` authorizes owning global functions.
    /// Iterators may share data and captured bindings. Protect the bytes as
    /// trusted program state and retire the donor after a successful handoff.
    ///
    /// # Errors
    /// Rejects non-generator delegates, custom next methods, async generators, expandos, pending jobs
    /// and unsupported frame or data layouts.
    pub fn snapshot_with_generators(
        &self,
        names: &[&str],
        generator_functions: &[&str],
    ) -> Result<Vec<u8>, OtterError> {
        self.snapshot_with_bindings(
            names,
            CheckpointBindings {
                generators: generator_functions,
                ..Default::default()
            },
        )
    }

    /// Capture one graph of globals, queued jobs and suspended frames.
    /// Authorize each function role independently. The donor retains its
    /// queue. Retire it after handoff and protect checkpoint integrity.
    ///
    /// # Errors
    /// Rejects unlisted functions, external work and unsupported data or frames.
    pub fn snapshot_with_bindings(
        &self,
        names: &[&str],
        bindings: CheckpointBindings<'_>,
    ) -> Result<Vec<u8>, OtterError> {
        self.runtime.context().global_object()?;
        if self.runtime.has_pending_external_snapshot_work() {
            return Err(snapshot_error(
                "global snapshot requires no pending external work",
            ));
        }
        otter_vm::snapshot::data::capture(&self.runtime.interp, names, bindings)
            .map_err(snapshot_error)
    }
}

impl crate::RuntimeBuilder {
    /// Build a fresh runtime under this host's policy from selected global data.
    /// The names must match the capture order exactly. Spent work carries
    /// forward under the receiving budget. Keep images in trusted storage
    /// when relying on their counters for quota enforcement.
    ///
    /// # Errors
    /// Rejects malformed data, binding collisions and resource exhaustion.
    pub fn build_from_globals(self, names: &[&str], bytes: &[u8]) -> Result<Runtime, OtterError> {
        restore_globals(
            &self.config.resource_account.clone(),
            self.config.work_budget,
            names,
            CheckpointBindings::default(),
            bytes,
            || self.build(),
        )
    }
}

pub(crate) fn restore_globals(
    account: &crate::ResourceAccount,
    budget: crate::WorkBudget,
    names: &[&str],
    bindings: CheckpointBindings<'_>,
    bytes: &[u8],
    build: impl FnOnce() -> Result<Runtime, OtterError>,
) -> Result<Runtime, OtterError> {
    let _lease = account
        .reserve_exact(
            crate::ResourceClass::SnapshotRestoreBytes,
            bytes.len() as u64,
        )
        .map_err(|error| OtterError::Resource { error })?;
    let graph = otter_vm::snapshot::data::GlobalData::decode(bytes, names, bindings)
        .map_err(snapshot_error)?;
    if !graph.fits_budget(budget) {
        return Err(snapshot_error("snapshot exceeds cumulative work budget"));
    }
    let mut runtime = build()?;
    graph
        .install(&mut runtime.interp)
        .map_err(map_native_error)?;
    Ok(runtime)
}
