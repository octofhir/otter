//! Runtime ownership of first-call compilation and code-cache writeback.
//!
//! # Contents
//! - One per-isolate cache shared by script delivery and both compile hooks.
//! - Source-ordered bodies, lookup by source range and compile inputs.
//!
//! # Invariants
//! - A URL selects the writeback slot. Only a borrow of the exact live
//!   source that populated it can read or change first-call bodies.
//! - Distinct cached scripts sharing a URL disable reuse for that URL.
//! - No lock spans a compiler or embedder callback. Only a cache miss
//!   reserves compiler input. Only an admitted body can be recorded.
//! - The VM sees the same verified module on both paths.
//!
//! # See also
//! - `crate::code_cache` owns the enclosing script and eval formats.

use crate::RuntimeCodeCacheHook;
use otter_bytecode::{LazyCompileRequest, VerifiedBytecodeModule, binary};
use otter_vm::CompileFailure;
use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicU64, Ordering},
};

const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
struct Body {
    fingerprint: u64,
    bytes: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct KeptScript {
    top: Vec<u8>,
    bodies: BTreeMap<(u32, u32), Body>,
    dirty: bool,
}

impl KeptScript {
    pub(crate) fn new(top: Vec<u8>) -> Self {
        Self {
            top,
            bodies: BTreeMap::new(),
            dirty: false,
        }
    }

    pub(crate) fn decode(top: &[u8], mut rest: &[u8]) -> Option<Self> {
        use crate::code_cache::take_u32;
        let count = take_u32(&mut rest)?;
        let mut bodies = BTreeMap::new();
        for _ in 0..count {
            let range = (take_u32(&mut rest)?, take_u32(&mut rest)?);
            let fingerprint = u64::from_le_bytes(rest.get(..8)?.try_into().ok()?);
            rest = &rest[8..];
            let length = take_u32(&mut rest)? as usize;
            if length > MAX_BODY_BYTES
                || bodies
                    .last_key_value()
                    .is_some_and(|(&last, _)| last >= range)
            {
                return None;
            }
            let bytes = rest.get(..length)?.to_vec();
            rest = &rest[length..];
            bodies.insert(range, Body { fingerprint, bytes });
        }
        if !rest.is_empty() {
            return None;
        }
        Some(Self {
            top: top.to_vec(),
            bodies,
            dirty: false,
        })
    }

    /// Write straight from the live index in source order. No body snapshots.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.top.len() + 4);
        bytes.extend_from_slice(&self.top);
        bytes.extend_from_slice(&(self.bodies.len() as u32).to_le_bytes());
        for (&(start, end), body) in &self.bodies {
            bytes.extend_from_slice(&start.to_le_bytes());
            bytes.extend_from_slice(&end.to_le_bytes());
            bytes.extend_from_slice(&body.fingerprint.to_le_bytes());
            bytes.extend_from_slice(&(body.bytes.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&body.bytes);
        }
        bytes
    }

    fn updated(&mut self) -> Option<Vec<u8>> {
        std::mem::take(&mut self.dirty).then(|| self.encode())
    }
}

#[derive(Default)]
struct State {
    hook: Option<Arc<dyn RuntimeCodeCacheHook>>,
    // An occupied URL with no script is permanently ambiguous.
    scripts: HashMap<Box<str>, Option<(otter_resource::WeakSource, KeptScript)>>,
}

#[derive(Default)]
pub(crate) struct CodeCache {
    pub(crate) cache_eval: bool,
    state: RwLock<State>,
    compiled: AtomicU64,
}

impl std::fmt::Debug for CodeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeCache")
            .field("compiled", &self.compiled())
            .finish_non_exhaustive()
    }
}

impl CodeCache {
    /// Custom compilers cannot consume eval entries from the default compiler.
    pub(crate) fn install(
        interp: &mut otter_vm::Interpreter,
        hooks: &crate::RuntimeHooks,
    ) -> Arc<Self> {
        let compiler = Arc::new(Self {
            cache_eval: hooks.compile_hook().is_none(),
            ..Self::default()
        });
        interp.set_source_compiler(Some(compiler.clone()));
        compiler
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, State> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn hook(&self) -> Option<Arc<dyn RuntimeCodeCacheHook>> {
        self.read().hook.clone()
    }

    pub(crate) fn set_hook(&self, hook: Option<Arc<dyn RuntimeCodeCacheHook>>) {
        let previous = std::mem::replace(&mut self.write().hook, hook);
        drop(previous);
    }

    pub(crate) fn compiled(&self) -> u64 {
        self.compiled.load(Ordering::Relaxed)
    }

    pub(crate) fn keep(
        &self,
        url: &str,
        source: &otter_resource::SharedSource,
        script: KeptScript,
    ) {
        let mut state = self.write();
        match state.scripts.entry(url.into()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(Some((source.downgrade(), script)));
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let slot = entry.get_mut();
                if let Some((owner, old)) = slot {
                    if old.top == script.top {
                        // Keep dirty bodies, but authorize the new linked text.
                        *owner = source.downgrade();
                    } else {
                        *slot = None;
                    }
                }
            }
        }
    }

    pub(crate) fn updated(&self, url: &str) -> Option<Vec<u8>> {
        let mut state = self.write();
        let (_, script) = state.scripts.get_mut(url)?.as_mut()?;
        script.updated()
    }

    pub(crate) fn updated_evals(&self) -> Vec<(String, Vec<u8>)> {
        self.write()
            .scripts
            .values_mut()
            .flatten()
            .filter_map(|(_, script)| {
                if !script.dirty {
                    return None;
                }
                let key = crate::code_cache::eval_entry_key(&script.top)?.to_owned();
                Some((key, script.updated()?))
            })
            .collect()
    }

    pub(crate) fn lazy_body(
        &self,
        input: LazyCompileRequest<'_>,
        account: &otter_resource::ResourceAccount,
    ) -> Result<VerifiedBytecodeModule, CompileFailure> {
        let url = input.module_url;
        let key = {
            let state = self.read();
            if let Some(Some((owner, script))) = state.scripts.get(url)
                && owner.matches(input.source)
                && let Some(lazy) = input.function.lazy
            {
                let fingerprint = fingerprint(input);
                if let Some(body) = script.bodies.get(&lazy.range)
                    && body.fingerprint == fingerprint
                    && let Ok(module) = binary::decode_module(&body.bytes)
                {
                    return Ok(module.with_module_url(url));
                }
                Some((lazy.range, fingerprint))
            } else {
                None
            }
        };
        let module = {
            let _lease = account
                .reserve_compilation(input.source)
                .map_err(CompileFailure::Resource)?;
            let raw = otter_compiler::compile_lazy_function(input)
                .map_err(crate::compile_hooks::compile_error)?;
            VerifiedBytecodeModule::new(raw).map_err(CompileFailure::InvalidBytecode)?
        };
        self.compiled.fetch_add(1, Ordering::Relaxed);
        if let Some((range, fingerprint)) = key
            && let Ok(bytes) = binary::encode_module_bounded(module.module(), MAX_BODY_BYTES)
            && let Some(Some((owner, script))) = self.write().scripts.get_mut(url)
            && owner.matches(input.source)
        {
            script.bodies.insert(range, Body { fingerprint, bytes });
            script.dirty = true;
        }
        Ok(module)
    }
}

// The enclosing script key covers the text and compiler. Relocation changes
// the URL, while the binding chain and resolved imports affect lowering.
fn fingerprint(input: LazyCompileRequest<'_>) -> u64 {
    let mut hasher = DefaultHasher::new();
    input.escaped.hash(&mut hasher);
    input.chain.fingerprint().hash(&mut hasher);
    input.script_lexicals.hash(&mut hasher);
    if let Some(requests) = input.requests {
        requests.bindings.hash(&mut hasher);
        requests.edges.hash(&mut hasher);
    }
    hasher.finish()
}
