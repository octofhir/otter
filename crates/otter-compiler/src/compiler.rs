//! Compiler stack and static name resolution across frames and contexts.
//!
//! The compile stack mirrors lexical function nesting: a child function is
//! compiled at its creation site, so every enclosing frame's scope stack is
//! frozen exactly as the child's closure context will see it. Resolution
//! walks that static chain innermost-first — the current frame's scopes, each
//! enclosing frame's scopes, then (for a direct-eval body) the caller's
//! context chain — counting one hop per scope that owns a context.
//!
//! # Contents
//! - [`Compiler`] — the frame stack plus compilation-unit state.
//! - [`ScopeLocation`] / [`Resolved`] / [`IdentifierResolution`] — a resolved binding and
//!   how to reach it (own register or slot, a slot `depth` hops out of the
//!   closure context, or the global environment), plus the eval-extension
//!   probe range when a sloppy direct eval may shadow it.
//! - [`VarTarget`] — where a sloppy eval or Annex B function sync writes its
//!   variable-scope binding.
//! - module-scope slot names ([`MODULE_ENV_BINDING`] and friends).
//!
//! # Invariants
//! - All function frames in a unit borrow the same caller chain and import tables.
//! - The stack is never empty while lowering.
//! - A depth counts only scopes that own a context; a function without
//!   contexts is transparent, and its closure context is its creator's.
//! - `Lookup*` operations are emitted exactly when a context carrying an
//!   eval extension lies strictly between the reference and its target
//!   (or anywhere on the chain for a global reference).
//! - Outer-frame register bindings are never reached: capture analysis
//!   promotes every name a nested function references to a slot.
//!
//! # See also
//! - `binding_emit` for the bytecode each resolution lowers to.
//! - `function_context` for per-frame scopes and contexts.
//! - `capture` for the capture pre-pass.

use crate::scope::CtxReg;
use crate::*;
use otter_bytecode::{EvalCallerChain, SlotKind};

/// Compile-time stack of function contexts. The innermost context
/// is at the top.
///
/// The compiler exposes the inner-most [`FunctionContext`] through
/// `Deref` / `DerefMut` so code uses `cx.emit`, `cx.scratch`, etc.
/// without referencing the stack explicitly.
#[derive(Debug)]
pub(crate) struct Compiler<'unit> {
    /// Source bindings are independent of the current function frame.
    pub(crate) environment: Option<&'unit otter_bytecode::LazyEnvironment>,
    /// Preloaded targets available to literal deferred imports.
    pub(crate) resolutions: &'unit [otter_bytecode::ModuleResolution],
    pub(crate) stack: Vec<FunctionContext>,
    /// A bare call may need an object receiver. The scope chain owns the objects.
    pub(crate) has_with: bool,
    /// Scopes outside this unit, borrowed for direct eval and lazy bodies.
    pub(crate) eval_chain: Option<&'unit EvalCallerChain>,
    /// One-shot: the next NAMED FunctionExpression lowering skips its
    /// §10.2.11 self-name funcEnv binding — §20.2.1.1
    /// CreateDynamicFunction's `function anonymous(...)` binds nothing.
    pub(crate) next_fn_expr_no_self_binding: bool,
    /// Home of the next method. Constructors carry their own class input.
    pub(crate) next_method_home: otter_bytecode::SuperBinding,
    /// One-shot byte range for the next compiled function's §20.2.3.5
    /// [[SourceText]] when it differs from the function-body span.
    pub(crate) next_fn_source_text_span: Option<(u32, u32)>,
    /// One-shot: the next compiled function is a method whose body may be
    /// compiled on first call — its form and the source range of its
    /// parameters and body.
    pub(crate) next_fn_lazy_method: Option<(otter_bytecode::LazyForm, (u32, u32))>,
    /// One-shot: the next compiled function is a named declaration.
    pub(crate) next_fn_declaration: bool,
    /// `Some` when functions of this unit compile their bodies on first
    /// call: the source facts their body compile parses with.
    pub(crate) lazy_unit: Option<LazyUnit>,
    /// `true` when compiling any `eval` body — §B.3.3.3 makes the
    /// Annex B global function extension *deletable* for eval code.
    pub(crate) in_eval: bool,
    /// `true` when compiling a *strict* `eval` body or a sloppy direct
    /// eval whose variable environment is a function's: top-level `var` /
    /// `function` declarations do not mirror onto the global object.
    pub(crate) suppress_global_mirror: bool,
    /// §16.1.7 — names of script top-level `var` and function
    /// declarations, which live as global-object properties. Empty for
    /// modules and function-caller eval bodies.
    pub(crate) script_global_vars: crate::HashSet<String>,
    /// §9.1.1.4 global declarative record — names of script
    /// top-level `let` / `const` / `class` declarations.
    pub(crate) script_global_lexicals: crate::HashSet<String>,
    /// Memoized `expr_number_typed` results, keyed by AST-node address.
    pub(crate) number_typed_cache: RefCell<HashMap<usize, bool>>,
    /// Module-wide resolution of class annotations.
    pub(crate) class_hints: crate::type_hints::ClassHints,
    /// Capture facts of the unit being compiled.
    pub(crate) capture: Rc<crate::capture::CaptureFacts>,
    /// Functions this body compile left unparsed, with their recorded facts.
    pub(crate) skips: Option<Rc<crate::preparse::SkipTable>>,
}

/// How a compile unit's source parses, for the body compiles of its lazily
/// compiled functions.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LazyUnit {
    pub(crate) module_goal: bool,
    pub(crate) typescript: bool,
    pub(crate) jsx: bool,
    /// Functions created by the unit's top level compile now; deeper ones
    /// can stay lazy. A CommonJS wrapper is called immediately after linking.
    pub(crate) top_level_eager: bool,
}

/// Position of a scope on the static chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeLocation {
    /// Scope `scope` of compile frame `frame`.
    Frame { frame: usize, scope: usize },
    /// Entry `hop` of the direct-eval caller chain.
    Chain { hop: usize },
}

/// Probe range of an eval-extension lookup: `depth` hops from `base`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LookupSite {
    pub(crate) base: CtxReg,
    pub(crate) depth: u16,
}

/// How a resolved binding is reached from the current frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    /// A binding of the current frame; `info.storage` addresses it.
    Own,
    /// Slot `slot` of the context `depth` hops out of the closure context.
    Outer { depth: u16, slot: u16 },
}

/// A statically resolved binding.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Resolved {
    pub(crate) location: ScopeLocation,
    pub(crate) info: BindingInfo,
    pub(crate) access: Access,
    /// Extension probe needed before the binding: a sloppy direct eval may
    /// have created a shadowing `var` between here and the binding.
    pub(crate) lookup: Option<LookupSite>,
}

impl Resolved {
    /// Slot index of a context-slot binding.
    pub(crate) fn slot(&self) -> Option<u16> {
        match (self.access, self.info.storage) {
            (Access::Outer { slot, .. }, _) => Some(slot),
            (Access::Own, BindingStorage::Slot { slot, .. }) => Some(slot),
            (Access::Own, BindingStorage::Register { .. }) => None,
        }
    }
}

/// Dynamic environments in source order followed by the static binding.
/// Each object is preceded by the end of the next extension segment, if
/// any. The final segment ends before the declaring scope.
pub(crate) struct IdentifierResolution {
    pub(crate) objects: Vec<(Resolved, Option<LookupSite>)>,
    pub(crate) tail: Option<LookupSite>,
    pub(crate) binding: Option<Resolved>,
}

/// Where a variable-scope binding (sloppy eval `var`, Annex B function
/// sync) is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VarTarget {
    /// A binding of the current frame.
    Own(BindingStorage),
    /// A caller variable-scope slot `depth` hops out of the closure context.
    Outer { depth: u16, slot: u16 },
    /// The eval extension of the caller's variable scope, `depth` hops out
    /// of the closure context.
    Extension { depth: u16 },
}

/// One scope visited by [`Compiler::walk_chain`].
#[derive(Debug, Clone, Copy)]
struct ChainEntry {
    location: ScopeLocation,
    /// Hop from the walk base when the scope owns a context.
    hop: Option<u16>,
    extension: bool,
    with: bool,
}

/// Walk state handed to each visited scope.
#[derive(Debug, Clone, Copy)]
struct WalkState {
    base: CtxReg,
    /// Hop of the current frame's closure context from the base; known once
    /// the current frame's scopes are walked.
    closure_hop: u16,
    /// Hop of the innermost extension-capable context seen so far.
    first_extension: Option<u16>,
}

impl Compiler<'_> {
    pub(crate) fn new(
        top: FunctionContext,
        capture: impl Into<Rc<crate::capture::CaptureFacts>>,
    ) -> Self {
        Self {
            stack: vec![top],
            has_with: false,
            environment: None,
            resolutions: &[],
            eval_chain: None,
            next_fn_expr_no_self_binding: false,
            next_method_home: otter_bytecode::SuperBinding::None,
            next_fn_source_text_span: None,
            next_fn_lazy_method: None,
            next_fn_declaration: false,
            lazy_unit: None,
            suppress_global_mirror: false,
            in_eval: false,
            script_global_vars: crate::HashSet::default(),
            script_global_lexicals: crate::HashSet::default(),
            number_typed_cache: RefCell::new(HashMap::default()),
            class_hints: Default::default(),
            capture: capture.into(),
            skips: None,
        }
    }

    /// Parsing context for await and yield in a deferred arrow.
    pub(crate) fn enclosing_function_kind(&self) -> (bool, bool) {
        self.stack
            .iter()
            .rev()
            .find(|frame| !frame.is_arrow)
            .map_or((false, false), |frame| (frame.is_async, frame.is_generator))
    }

    pub(crate) fn top_mut(&mut self) -> &mut FunctionContext {
        self.stack
            .last_mut()
            .expect("compiler context stack is empty")
    }

    pub(crate) fn push(&mut self, ctx: FunctionContext) {
        self.stack.push(ctx);
    }

    pub(crate) fn pop(&mut self) -> FunctionContext {
        self.stack
            .pop()
            .expect("compiler pop on empty context stack")
    }

    /// Walk the static chain innermost-first — the current frame's scopes,
    /// each enclosing frame's scopes, then the eval caller chain — until
    /// `visit` returns `Some`. `visit` sees each scope before it is counted
    /// as an extension, so `first_extension` covers only inner scopes.
    fn walk_chain<T>(
        &self,
        mut visit: impl FnMut(&ChainEntry, &WalkState) -> Option<T>,
    ) -> Option<T> {
        let top = self.stack.len() - 1;
        let mut state = WalkState {
            base: self.stack[top].innermost_ctx(),
            closure_hop: 0,
            first_extension: None,
        };
        let mut hop: u32 = 0;
        for frame_index in (0..=top).rev() {
            let frame = &self.stack[frame_index];
            for scope_index in (0..frame.scopes.len()).rev() {
                let scope = &frame.scopes[scope_index];
                let this_hop = scope
                    .context
                    .map(|_| u16::try_from(hop).unwrap_or(u16::MAX));
                let entry = ChainEntry {
                    location: ScopeLocation::Frame {
                        frame: frame_index,
                        scope: scope_index,
                    },
                    hop: this_hop,
                    with: scope.kind == otter_bytecode::ScopeKind::With,
                    extension: this_hop.is_some() && scope.flags.has_extension,
                };
                if let Some(found) = visit(&entry, &state) {
                    return Some(found);
                }
                if this_hop.is_some() {
                    hop += 1;
                }
                if entry.extension && state.first_extension.is_none() {
                    state.first_extension = entry.hop;
                }
            }
            if frame_index == top {
                state.closure_hop = u16::try_from(hop).unwrap_or(u16::MAX);
            }
        }
        if let Some(chain) = self.eval_chain {
            for (index, scope) in chain.scopes.iter().enumerate() {
                let entry = ChainEntry {
                    location: ScopeLocation::Chain { hop: index },
                    hop: Some(u16::try_from(hop + index as u32).unwrap_or(u16::MAX)),
                    with: scope.descriptor.kind == otter_bytecode::ScopeKind::With,
                    extension: scope.descriptor.flags.has_extension,
                };
                if let Some(found) = visit(&entry, &state) {
                    return Some(found);
                }
                if entry.extension && state.first_extension.is_none() {
                    state.first_extension = entry.hop;
                }
            }
        }
        None
    }

    /// Binding record of `name` directly in the scope at `location`.
    pub(crate) fn binding_at(&self, location: ScopeLocation, name: &str) -> Option<BindingInfo> {
        match location {
            ScopeLocation::Frame { frame, scope } => {
                self.stack[frame].scopes[scope].bindings.get(name).copied()
            }
            ScopeLocation::Chain { hop } => {
                let descriptor = &self.eval_chain?.scopes.get(hop)?.descriptor;
                let slot = descriptor.slot_index(name)?;
                let kind = descriptor.slots[slot].kind;
                let mut info = BindingInfo::new(
                    BindingStorage::Slot {
                        ctx: CtxReg::Closure,
                        slot: slot as u16,
                    },
                    kind,
                );
                info.initialized = true;
                info.fn_self_name = matches!(kind, SlotKind::FnSelfName | SlotKind::Class);
                Some(info)
            }
        }
    }

    fn resolve_entry(
        &self,
        entry: &ChainEntry,
        state: &WalkState,
        info: BindingInfo,
    ) -> Option<Resolved> {
        let top = self.stack.len() - 1;
        let own = matches!(entry.location, ScopeLocation::Frame { frame, .. } if frame == top);
        let access = if own {
            Access::Own
        } else {
            let BindingStorage::Slot { slot, .. } = info.storage else {
                return None;
            };
            let hop = entry.hop?;
            Access::Outer {
                depth: hop.checked_sub(state.closure_hop)?,
                slot,
            }
        };
        let lookup = match (entry.hop, info.storage) {
            (Some(target), BindingStorage::Slot { .. })
                if state.first_extension.is_some_and(|hop| hop < target) =>
            {
                Some(LookupSite {
                    base: state.base,
                    depth: target,
                })
            }
            _ => None,
        };
        Some(Resolved {
            location: entry.location,
            info,
            access,
            lookup,
        })
    }

    /// Resolve `name` to its innermost static binding, if any. An
    /// outer-frame register binding (never reachable) is skipped.
    pub(crate) fn resolve_name(&self, name: &str) -> Option<Resolved> {
        self.walk_chain(|entry, state| {
            let info = self.binding_at(entry.location, name)?;
            self.resolve_entry(entry, state, info)
        })
    }

    /// Hidden lexical keys cannot be intercepted by a dynamic environment.
    pub(crate) fn resolve_internal(&self, name: &str) -> Option<Resolved> {
        let mut binding = self.resolve_name(name)?;
        binding.lookup = None;
        Some(binding)
    }

    /// A hidden slot alongside an already resolved binding. Preserve the
    /// exact declaring scope and closure depth. Synthetic keys cannot be
    /// shadowed by eval or a with object.
    pub(crate) fn sibling_slot(&self, anchor: &Resolved, name: &str) -> Option<Resolved> {
        let info = self.binding_at(anchor.location, name)?;
        let BindingStorage::Slot { slot, .. } = info.storage else {
            return None;
        };
        let access = match anchor.access {
            Access::Own => Access::Own,
            Access::Outer { depth, .. } => Access::Outer { depth, slot },
        };
        Some(Resolved {
            location: anchor.location,
            info,
            access,
            lookup: None,
        })
    }

    /// Resolve a source identifier in one walk. Only object environments
    /// encountered before its lexical binding can intercept the reference.
    pub(crate) fn resolve_identifier(
        &self,
        name: &str,
        span: (u32, u32),
    ) -> Result<IdentifierResolution, CompileError> {
        let mut objects = Vec::new();
        let mut pending_extension = None;
        let binding = self
            .walk_chain(|entry, state| {
                if entry.with {
                    let Some(mut object) = self
                        .binding_at(entry.location, WITH_OBJECT_BINDING)
                        .and_then(|info| self.resolve_entry(entry, state, info))
                    else {
                        return Some(Err(CompileError::Unsupported {
                            node: "with environment not reachable from this scope".to_owned(),
                            span,
                        }));
                    };
                    // The synthetic slot cannot be shadowed by an eval declaration.
                    object.lookup = None;
                    objects.push((object, pending_extension.take()));
                    return None;
                }
                // An eval var in the declaring scope rebinds its slot.
                // Only extensions strictly inside that scope can intercept.
                if let Some(info) = self.binding_at(entry.location, name)
                    && let Some(binding) = self.resolve_entry(entry, state, info)
                {
                    return Some(Ok(binding));
                }
                if entry.extension {
                    pending_extension = entry.hop.map(|hop| LookupSite {
                        base: state.base,
                        depth: hop.saturating_add(1),
                    });
                }
                None
            })
            .transpose()?;
        Ok(IdentifierResolution {
            objects,
            tail: pending_extension,
            binding,
        })
    }
}

/// Module-scope slot holding the module environment object.
pub(crate) const MODULE_ENV_BINDING: &str = "%module_env";
/// Module-scope slot holding the `import.meta` object.
pub(crate) const IMPORT_META_BINDING: &str = "%import_meta";

impl std::ops::Deref for Compiler<'_> {
    type Target = FunctionContext;
    fn deref(&self) -> &Self::Target {
        self.stack.last().expect("compiler context stack is empty")
    }
}

impl std::ops::DerefMut for Compiler<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.stack
            .last_mut()
            .expect("compiler context stack is empty")
    }
}
