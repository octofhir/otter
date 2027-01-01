//! Capture analysis: which of a scope's own bindings must live in a context
//! slot rather than a register.
//!
//! A binding needs a slot when a nested function references it, when any
//! direct eval (strict or sloppy) can see it, when a sloppy mapped arguments
//! object aliases it, or — for a derived constructor's `this` — when an
//! arrow, a direct eval, or an arrow `super()` observes it. Over-promotion is
//! sound (a slot nothing reads), under-promotion is not.
//!
//! # Contents
//! - [`CaptureFacts`] — one post-order pass over a compile unit. For every
//!   function body, static block and the unit itself it records the names the
//!   scope declares, the names its nested functions reference, the names it
//!   or a nested scope assigns, how far a direct eval reaches, whether the
//!   scope reads `arguments` and whether that object escapes beyond `.length`
//!   and element reads; for the whole unit, the source position of every
//!   identifier reference, write and direct eval, answering "does this range mention
//!   `x`" by binary search.
//! - [module] gathers requests and exports alongside scope analysis.
//! - [declarations] records each scope’s bindings and Annex B candidates.
//! - Retained eval nodes use the capture walk's existing function indices.
//! - Block and loop lowering query the same reference and eval positions.
//! - Object literals needing a home slot for a method's lexical super or eval.
//! - Top-level suspension, receiver capture, `with` reachability and legacy `.arguments` reads.
//! - [`CaptureFacts::of_checked_unit`] — the same pass feeding the unit's
//!   early-error passes ([`crate::strict_validation::EarlyErrors`]) every
//!   node, so a compile unit is walked once for both.
//!
//! # Invariants
//! - Every scope is walked once; a nested scope hands its ancestors only the
//!   names that escape it. Names are compared by spelling: a nested function
//!   uses separate visibility for parameters and the body. A body declaration
//!   cannot hide a reference or write from a parameter initializer. Block
//!   shadowing may conservatively over-promote an outer binding.
//! - Each open scope accumulates binding facts in one table. Closing it
//!   resolves which names escape and publishes sorted facts for lowering.
//! - The original AST identifies early-call function literals for both lazy-body
//!   preparation and code generation.
//! - Facts are keyed by AST node address and valid while the unit's AST lives;
//!   every function body and static block the compiler lowers belongs to the
//!   analyzed unit.
//!
//! # See also
//! - `hoist` uses reference positions to prove clause-local storage.
//! - `hoist` chooses context storage from capture and branch-entry facts.

use crate::HashSet;
pub(crate) use declarations::for_each_bound_identifier;

use crate::lazy::Target;
use oxc_ast::ast::{
    ArrowFunctionExpression, BindingPattern, Class, Expression, Function, Statement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

mod declarations;
mod module;
use declarations::Kind;
pub(crate) use declarations::{Declarations, Lexical, function_at};
pub use module::{ModuleAnalysis, analyze_module, prefetch_module_requests};
pub(crate) type NameId = u32;

/// Capture-relevant facts of one scope: a function body, a class static
/// block, or the compile unit's top level.
/// A finished set of name ids: sorted, searched by bisection. A scope's
/// facts are written once, when the walk leaves it, and read many times.
#[derive(Debug, Default)]
struct IdSet(Box<[NameId]>);

impl IdSet {
    fn of(ids: impl Iterator<Item = NameId>) -> Self {
        Self::from_unsorted(ids.collect())
    }

    fn from_unsorted(mut ids: Vec<NameId>) -> Self {
        ids.sort_unstable();
        Self(ids.into_boxed_slice())
    }

    fn contains(&self, id: &NameId) -> bool {
        self.0.binary_search(id).is_ok()
    }

    fn iter(&self) -> impl Iterator<Item = &NameId> + '_ {
        self.0.iter()
    }
}

/// Arrows share their receiver with their lexical parent. Methods, ordinary
/// functions, field initializers and static blocks establish a new receiver.
#[derive(Debug, Default)]
struct ReceiverFacts {
    needs_home: bool,
    captures_this: bool,
    reads_dot_arguments: bool,
}

#[derive(Debug, Default)]
pub(crate) struct ScopeFacts {
    pub(crate) formals: crate::Formals,
    /// Names declared at any block depth of the scope's own code (parameters,
    /// declarations, catch parameters, function and class names).
    own: Vec<NameId>,
    /// Names referenced from functions nested in the scope (and from class
    /// field initializers and static blocks, which lower to nested frames).
    inner: IdSet,
    /// A direct eval in the scope or in a nested function that does not
    /// rebind `eval`.
    nested_eval: bool,
    /// Names referenced inside the scope that it does not bind.
    escape: IdSet,
    /// `nested_eval`, unless the scope binds `eval`.
    escape_eval: bool,
    /// A direct eval in the parameter list's own code.
    params_eval: bool,
    /// A direct eval in the body's own code (outside nested functions,
    /// arrows and classes).
    body_eval: bool,
    /// `arguments` is referenced outside nested non-arrow functions and
    /// class field initializers.
    arguments_reads: u32,
    /// Eligible apply calls each account for exactly one identifier read.
    forwarded_reads: u32,
    receiver: ReceiverFacts,
    /// The scope's `arguments` object can be exposed, including as the
    /// receiver of a prototype getter for a missing element.
    arguments_escapes: bool,
    /// Names assigned in the scope's code or in a nested scope that does not
    /// bind them, by spelling (block shadowing only over-reports).
    assigned: IdSet,
    /// The part of `assigned` the scope does not bind: what it hands its
    /// ancestors.
    escape_writes: IdSet,
    /// Source range of the parameters and body.
    range: (u32, u32),
}

impl ScopeFacts {
    /// The derived constructor needs a shared, initially unbound receiver.
    pub(crate) fn captures_this(&self) -> bool {
        self.receiver.captures_this
    }

    /// This function or a nested arrow observes legacy function.arguments.
    pub(crate) fn reads_dot_arguments(&self) -> bool {
        self.receiver.reads_dot_arguments
    }

    /// A direct eval in the parameter list's own code.
    pub(crate) fn params_eval(&self) -> bool {
        self.params_eval
    }

    /// A direct eval in the body's own code.
    pub(crate) fn body_eval(&self) -> bool {
        self.body_eval
    }

    /// The scope reads its own `arguments` (arrows included).
    pub(crate) fn uses_arguments(&self) -> bool {
        self.arguments_reads != 0
    }

    /// Only direct reads of the implicit binding may use the current
    /// activation's incoming argument list. Explicit bindings, including
    /// block-scoped shadowing, conservatively retain ordinary lowering.
    pub(crate) fn arguments_forward_only(&self) -> bool {
        self.arguments_reads != 0
            && self.arguments_reads == self.forwarded_reads
            && !self.own.contains(&ARGUMENTS)
    }

    /// A read, mutation or capture may expose the arguments identity
    /// while at least one formal aliases it.
    pub(crate) fn arguments_escapes(&self) -> bool {
        self.arguments_escapes
    }

    /// Names referenced inside the scope that it does not bind.
    pub(crate) fn escape(&self) -> impl Iterator<Item = NameId> + '_ {
        self.escape.iter().copied()
    }

    /// Names assigned inside the scope that it does not bind.
    pub(crate) fn escape_writes(&self) -> impl Iterator<Item = NameId> + '_ {
        self.escape_writes.iter().copied()
    }

    /// A direct eval in the scope reaches its ancestors.
    pub(crate) fn escape_eval(&self) -> bool {
        self.escape_eval
    }
}

/// Capture facts of one compile unit.
#[derive(Debug, Default)]
pub(crate) struct CaptureFacts {
    /// Await expression, for-await or await-using in the unit's own code.
    pub(crate) top_level_await: bool,
    names: Vec<Box<str>>,
    /// Name ids by spelling, hashed the way the parser already hashed every
    /// identifier: an [`oxc_str::Ident`] looks its name up without hashing
    /// its bytes again.
    ids: hashbrown::HashTable<NameId>,
    scopes: FxHashMap<usize, ScopeFacts>,
    declarations: FxHashMap<usize, Declarations>,
    unit: ScopeFacts,
    /// Start offsets of every identifier reference, per name, ascending.
    references: Vec<Vec<u32>>,
    /// Writes ordered by name and then source offset. Shadowing is conservative.
    writes: Vec<(NameId, u32)>,
    /// Start offsets of every direct-eval call, ascending.
    evals: Vec<u32>,
    /// Object literals whose methods need a captured [[HomeObject]].
    object_homes: FxHashSet<u32>,
    /// A with body creates a closure or class, or executes direct eval.
    captured_with: FxHashSet<u32>,
    /// Every function and arrow of the unit, parents before children.
    functions: Vec<FunctionNode>,
    /// Function literals likely to run during initialization. Preparse and lowering
    /// use the same decision even after expression wrappers have been erased.
    pub(crate) eager_functions: FxHashSet<u32>,
    /// Function nodes by span start.
    function_by_start: FxHashMap<u32, u32>,
}

/// One function or arrow of the unit, for the preparse facts a lazy record
/// carries about the functions inside it.
#[derive(Debug)]
pub(crate) struct FunctionNode {
    /// Span of the function node.
    pub(crate) span: (u32, u32),
    /// The body statements a body compile may leave unparsed: `Some` for a
    /// plain function, not a method value, not run where it stands, with
    /// statements long enough to be worth it.
    pub(crate) blank: Option<(u32, u32)>,
    /// This compile already left the body unparsed: its facts are recorded.
    pub(crate) recorded: bool,
    /// Key of the body's [`ScopeFacts`].
    pub(crate) key: usize,
    /// Functions and arrows directly inside it.
    pub(crate) children: Vec<u32>,
}

impl CaptureFacts {
    /// Analyze a unit whose skipped functions' bodies were left out of its
    /// text: each one hands its ancestors what `skips` recorded for it, as
    /// if its body had been walked.
    #[must_use]
    pub(crate) fn of_unit_skipping(
        stmts: &[Statement<'_>],
        skips: Option<&crate::preparse::SkipTable>,
    ) -> Self {
        Self::analyze(stmts, skips, None, None, None).0
    }

    /// Analyze the top-level statements of one compile unit and, in the same
    /// walk, run its early-error passes over every node.
    #[must_use]
    pub(crate) fn of_checked_unit<'a>(
        stmts: &[Statement<'a>],
        targets: Option<&mut Vec<Target<'a, 'a>>>,
        module: Option<&mut module::ModuleItems>,
        early: crate::strict_validation::EarlyErrors,
    ) -> (Self, crate::strict_validation::EarlyErrors) {
        let (facts, early) = Self::analyze(stmts, None, Some(early), targets, module);
        (facts, early.expect("the walk returns the passes it ran"))
    }

    fn analyze<'a>(
        stmts: &[Statement<'a>],
        skips: Option<&crate::preparse::SkipTable>,
        early: Option<crate::strict_validation::EarlyErrors>,
        targets: Option<&mut Vec<Target<'a, 'a>>>,
        module: Option<&mut module::ModuleItems>,
    ) -> (Self, Option<crate::strict_validation::EarlyErrors>) {
        let mut builder = Builder {
            targets,
            module,
            skips,
            early,
            ..Builder::default()
        };
        builder.facts.intern("arguments");
        builder.facts.intern("eval");
        builder.frames.push(Frame::new(FrameKind::Unit, 0));
        builder.open(
            declarations::key(stmts),
            if builder.module.is_some() {
                Kind::Module
            } else {
                Kind::Body
            },
        );
        builder.walk_list(stmts, 0);
        builder.close();
        let mut unit = builder.frames.pop().expect("unit frame");
        unit.facts.inner = IdSet::of(
            unit.names
                .iter()
                .filter_map(|(&name, &flags)| (flags & NESTED_REFERENCE != 0).then_some(name)),
        );
        let mut facts = builder.facts;
        facts.unit = unit.facts;
        for positions in &mut facts.references {
            positions.sort_unstable();
        }
        facts.writes.sort_unstable();
        facts.evals.sort_unstable();
        (facts, builder.early)
    }

    /// Facts of a function or arrow body of this unit.
    pub(crate) fn function(&self, body: crate::body::Body<'_, '_>) -> &ScopeFacts {
        self.scope(body.key())
    }

    /// Facts of a class static block of this unit.
    pub(crate) fn static_block(&self, body: &oxc_allocator::Vec<'_, Statement<'_>>) -> &ScopeFacts {
        self.scope(std::ptr::from_ref(body) as usize)
    }

    /// Facts of the unit's top level.
    pub(crate) fn unit(&self) -> &ScopeFacts {
        &self.unit
    }

    /// The spelling of a name id.
    pub(crate) fn name(&self, id: NameId) -> &str {
        &self.names[id as usize]
    }

    /// The function or arrow whose span starts at `start`.
    pub(crate) fn function_node(&self, start: u32) -> Option<&FunctionNode> {
        let index = *self.function_by_start.get(&start)?;
        Some(&self.functions[index as usize])
    }

    /// A start offset is a lookup key. Reuse requires the entire node range.
    pub(crate) fn function_index(&self, range: (u32, u32)) -> Option<usize> {
        let index = *self.function_by_start.get(&range.0)? as usize;
        (self.functions[index].span == range).then_some(index)
    }

    /// A function node by index.
    pub(crate) fn function_at(&self, index: u32) -> &FunctionNode {
        &self.functions[index as usize]
    }

    /// The facts of a function node's body.
    pub(crate) fn node_scope(&self, node: &FunctionNode) -> &ScopeFacts {
        self.scope(node.key)
    }

    fn scope(&self, key: usize) -> &ScopeFacts {
        self.scopes
            .get(&key)
            .expect("capture facts cover every scope of the compile unit")
    }

    /// Own names that a nested function references — every own name when a
    /// direct eval reaches the scope. `with_arguments` counts the scope's
    /// `arguments` binding among its own names.
    pub(crate) fn captured(
        &self,
        scope: &ScopeFacts,
        with_arguments: bool,
        expose_all: bool,
    ) -> HashSet<String> {
        let arguments = with_arguments.then_some(ARGUMENTS);
        scope
            .own
            .iter()
            .copied()
            .chain(arguments)
            .filter(|id| expose_all || scope.nested_eval || scope.inner.contains(id))
            .map(|id| self.names[id as usize].to_string())
            .collect()
    }

    pub(crate) fn assigned_formal(&self, scope: &ScopeFacts) -> bool {
        scope.formals.names().any(|id| scope.assigned.contains(&id))
    }

    /// Whether a function nested in the scope references `name`.
    pub(crate) fn inner_references(&self, scope: &ScopeFacts, name: &str) -> bool {
        self.id_of(name).is_some_and(|id| scope.inner.contains(&id))
    }

    /// Whether the scope's parameters or body name `name` at any depth,
    /// shadowed or not.
    pub(crate) fn references(&self, scope: &ScopeFacts, name: &str) -> bool {
        self.references_in_range(name, scope.range)
    }

    /// Whether an AST region references `name`, including assignments and
    /// nested functions. Shadowed names conservatively count as references.
    pub(crate) fn references_in_range(&self, name: &str, range: (u32, u32)) -> bool {
        self.id_of(name)
            .and_then(|id| self.references.get(id as usize))
            .is_some_and(|positions| any_within(positions, range))
    }

    /// A local register cannot be mutated through closures or mapped arguments.
    /// Only explicit writes in later operands can invalidate its value.
    pub(crate) fn may_write(&self, name: &str, start: u32, end: u32) -> bool {
        if start == end {
            return false;
        }
        let Some(id) = self.id_of(name) else {
            return true;
        };
        let i = self.writes.partition_point(|&entry| entry < (id, start));
        start > end
            || self
                .writes
                .get(i)
                .is_some_and(|&(n, at)| n == id && at < end)
            || any_within(&self.evals, (start, end))
    }

    pub(crate) fn with_needs_context(&self, start: u32) -> bool {
        self.captured_with.contains(&start)
    }

    pub(crate) fn object_needs_home(&self, start: u32) -> bool {
        self.object_homes.contains(&start)
    }

    /// Whether the scope contains a direct eval at any depth.
    pub(crate) fn contains_eval(&self, scope: &ScopeFacts) -> bool {
        any_within(&self.evals, scope.range)
    }

    /// Field initializers run in a different frame from their computed key.
    /// A skipped nested function contributes its eval at its start position.
    pub(crate) fn expression_contains_eval(&self, expr: &Expression<'_>) -> bool {
        let span = oxc_span::GetSpan::span(expr);
        any_within(&self.evals, (span.start, span.end))
    }

    /// Whether the unit contains a direct eval anywhere.
    pub(crate) fn unit_contains_eval(&self) -> bool {
        !self.evals.is_empty()
    }

    /// Record a reference to `id` at source offset `at`.
    fn reference(&mut self, id: NameId, at: u32) {
        let index = id as usize;
        if self.references.len() <= index {
            self.references.resize_with(index + 1, Vec::new);
        }
        self.references[index].push(at);
    }

    /// The id of `name`, if the unit names it.
    pub(crate) fn id_of(&self, name: &str) -> Option<NameId> {
        self.find(
            std::hash::BuildHasher::hash_one(&oxc_str::IdentBuildHasher, name),
            name,
        )
    }

    fn find(&self, hash: u64, name: &str) -> Option<NameId> {
        self.ids
            .find(hash, |&id| &*self.names[id as usize] == name)
            .copied()
    }

    pub(crate) fn intern(&mut self, name: &str) -> NameId {
        self.intern_hashed(
            std::hash::BuildHasher::hash_one(&oxc_str::IdentBuildHasher, name),
            name,
        )
    }

    /// [`Self::intern`] of an identifier, by the hash it carries.
    fn intern_ident(&mut self, name: oxc_str::Ident<'_>) -> NameId {
        self.intern_hashed(
            std::hash::BuildHasher::hash_one(&oxc_str::IdentBuildHasher, name),
            &name,
        )
    }

    fn intern_hashed(&mut self, hash: u64, name: &str) -> NameId {
        if let Some(id) = self.find(hash, name) {
            return id;
        }
        let id = NameId::try_from(self.names.len()).expect("name table exceeds u32");
        self.names.push(name.into());
        let names = &self.names;
        self.ids.insert_unique(hash, id, |&id| {
            std::hash::BuildHasher::hash_one(&oxc_str::IdentBuildHasher, &*names[id as usize])
        });
        id
    }
}

pub(crate) const ARGUMENTS: NameId = 0;
const EVAL: NameId = 1;

fn any_within(sorted: &[u32], (start, end): (u32, u32)) -> bool {
    let first = sorted.partition_point(|&position| position < start);
    sorted.get(first).is_some_and(|&position| position < end)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Unit,
    Function,
    Arrow,
    StaticBlock,
}

/// Names referenced in the scope, including references escaping nested scopes.
const REFERENCED: u8 = 1 << 0;
/// Parameters and the implicit arguments binding cover both environments.
const BOUND: u8 = 1 << 1;
/// A var declaration at any block depth.
const VAR: u8 = 1 << 2;
/// Assigned here or by nested code resolving outside its own scope.
const ASSIGNED: u8 = 1 << 3;
/// Referenced by nested code, including class field initializers.
const NESTED_REFERENCE: u8 = 1 << 4;
/// Direct lexical or function declaration of the function body.
const BODY_BOUND: u8 = 1 << 5;
/// Parameter expressions run before the body environment exists.
const PARAM_READ: u8 = 1 << 6;
const PARAM_WRITE: u8 = 1 << 7;

#[derive(Debug)]
struct Frame {
    kind: FrameKind,
    key: usize,
    facts: ScopeFacts,
    /// References, declarations and writes keyed by the unit's name id.
    names: FxHashMap<NameId, u8>,
    /// Grouped function initializers in this frame, indexed by binding name.
    grouped_initializers: FxHashMap<NameId, u32>,
    class_depth: u32,
    /// Field values run in a separate activation. Computed keys and
    /// heritage still use the enclosing arguments and await context.
    in_field_value: bool,
    /// Inside a class field initializer or computed field key.
    field_depth: u32,
    in_params: bool,
    // Parameter-only restrictions stop at nested function and static-block frames.
    forbid_await: bool,
    forbid_yield: bool,
}

impl Frame {
    fn new(kind: FrameKind, key: usize) -> Self {
        Self {
            kind,
            key,
            facts: ScopeFacts::default(),
            names: FxHashMap::default(),
            grouped_initializers: FxHashMap::default(),
            class_depth: 0,
            in_field_value: false,
            field_depth: 0,
            in_params: false,
            forbid_await: false,
            forbid_yield: false,
        }
    }

    fn mark(&mut self, name: NameId, flags: u8) {
        let entry = self.names.entry(name).or_default();
        *entry |= flags;
        if self.in_params {
            if flags & REFERENCED != 0 {
                *entry |= PARAM_READ;
            }
            if flags & ASSIGNED != 0 {
                *entry |= PARAM_WRITE;
            }
        }
    }
}

#[derive(Default)]
struct Builder<'s, 'a> {
    /// Present only for an unchanged, retained OXC parser arena.
    targets: Option<&'s mut Vec<Target<'a, 'a>>>,
    facts: CaptureFacts,
    frames: Vec<Frame>,
    declarations: Vec<declarations::Scope>,
    var_serial: u32,
    module: Option<&'s mut module::ModuleItems>,
    // Set only for the declaration itself. An initializer may contain
    // another declaration list whose names do not belong to this export.
    lexical_clause: Option<(u32, bool)>,
    iteration_write: bool,
    /// Reset at the start of a with body and merged into enclosing bodies.
    captures_with: bool,
    /// Start of the `arguments` reference that is the object of the member
    /// read being visited.
    arguments_read: Option<u32>,
    /// Functions whose bodies were left out of the text, by span start.
    skips: Option<&'s crate::preparse::SkipTable>,
    /// Finished frames whose name tables the next scopes reuse.
    spare_frames: Vec<Frame>,
    /// The function node being walked, innermost last.
    function_stack: Vec<u32>,
    /// Exact method value under the current key, including nested keys.
    method_value: Option<(u32, oxc_ast::ast::MethodDefinitionKind)>,
    /// The unit's early-error passes, fed every node of this one walk.
    early: Option<crate::strict_validation::EarlyErrors>,
}

impl<'arena> Builder<'_, 'arena> {
    fn top(&mut self) -> &mut Frame {
        self.frames.last_mut().expect("scope frame")
    }

    fn own(&mut self, name: &str) {
        let id = self.facts.intern(name);
        let frame = self.top();
        if frame.class_depth == 0 {
            frame.facts.own.push(id);
        }
    }

    fn walk_callable(
        &mut self,
        target: Target<'_, 'arena>,
        formals: crate::Formals,
        body: crate::body::Body<'_, 'arena>,
        blank: Option<(u32, u32)>,
        skipped: Option<(u32, crate::preparse::SkippedFacts<'_>)>,
    ) {
        self.open_function_node(target, blank, skipped.is_some(), body.key());
        let (kind, params, forbid_await, forbid_yield) = match target {
            Target::Function(f) => (FrameKind::Function, &f.params, f.r#async, f.generator),
            Target::Arrow(a) => (FrameKind::Arrow, &a.params, true, true),
        };
        let mut frame = self.fresh_frame(kind, body.key());
        frame.forbid_await = forbid_await;
        frame.forbid_yield = forbid_yield;
        for id in formals.names() {
            frame.facts.own.push(id);
            frame.mark(id, BOUND);
        }
        frame.facts.formals = formals;
        self.frames.push(frame);
        // A skipped body's references to names around it sit at the
        // function's start: every range query that covers the function
        // covers them.
        if let Some((at, facts)) = &skipped {
            for name in facts.escape() {
                let id = self.facts.intern(name);
                self.facts.reference(id, *at);
            }
            if facts.contains_eval() {
                self.facts.evals.push(*at);
            }
        }
        self.top().in_params = true;
        self.visit_formal_parameters(params);
        self.top().in_params = false;
        if kind == FrameKind::Function {
            self.top().mark(ARGUMENTS, BOUND);
        }
        body.visit(self);
        if let Some((_, facts)) = skipped {
            for name in facts.escape() {
                let id = self.facts.intern(name);
                self.top().mark(id, REFERENCED);
            }
            for name in facts.escape_writes() {
                let id = self.facts.intern(name);
                let frame = self.top();
                frame.grouped_initializers.remove(&id);
                frame.mark(id, ASSIGNED);
            }
            if facts.escape_eval() {
                self.top().facts.nested_eval = true;
            }
        }
        let span = body.span();
        let start = params.span.start.min(span.start);
        self.exit((start, span.end));
        self.function_stack.pop();
    }

    /// Allocate one index for the capture facts and optional retained AST node.
    fn open_function_node(
        &mut self,
        node: Target<'_, 'arena>,
        blank: Option<(u32, u32)>,
        recorded: bool,
        key: usize,
    ) {
        self.captures_with = true;
        let index = u32::try_from(self.facts.functions.len()).expect("function count fits u32");
        let span = match node {
            Target::Function(f) => f.span,
            Target::Arrow(a) => a.span,
        };
        let span = (span.start, span.end);
        if let Some(targets) = self.targets.take() {
            // OXC allocates both node kinds in the parser arena. Only an
            // unmodified retained parse requests these arena-lifetime borrows.
            debug_assert_eq!(targets.len(), index as usize);
            targets.push(match node {
                Target::Function(f) => Target::Function(self.alloc(f)),
                Target::Arrow(a) => Target::Arrow(self.alloc(a)),
            });
            self.targets = Some(targets);
        }
        if let Some(&parent) = self.function_stack.last() {
            self.facts.functions[parent as usize].children.push(index);
        }
        self.facts.functions.push(FunctionNode {
            span,
            blank,
            recorded,
            key,
            children: Vec::new(),
        });
        self.facts.function_by_start.insert(span.0, index);
        self.function_stack.push(index);
    }

    fn exit(&mut self, range: (u32, u32)) {
        let mut frame = self.frames.pop().expect("scope frame");
        let parent = self.top();
        let is_static_block = frame.kind == FrameKind::StaticBlock;
        let bound = if is_static_block {
            BOUND
        } else {
            BOUND | BODY_BOUND | VAR
        };
        let escape_eval = frame.facts.nested_eval
            && frame.names.get(&EVAL).is_none_or(|flags| {
                flags & bound == 0 || (flags & BOUND == 0 && flags & PARAM_READ != 0)
            });
        let mut inner = Vec::new();
        let mut escape = Vec::new();
        let mut assigned = Vec::new();
        let mut escape_writes = Vec::new();
        for (&name, &flags) in &frame.names {
            let mut parent_flags = 0;
            if is_static_block && flags & VAR != 0 {
                parent_flags |= VAR;
            }
            if flags & NESTED_REFERENCE != 0 {
                inner.push(name);
            }
            if flags & ASSIGNED != 0 {
                assigned.push(name);
            }
            let body_visible = flags & bound == 0;
            let parameter_visible = flags & BOUND == 0;
            if (body_visible && flags & REFERENCED != 0)
                || (parameter_visible && flags & PARAM_READ != 0)
            {
                escape.push(name);
                parent_flags |= REFERENCED | NESTED_REFERENCE;
            }
            if (body_visible && flags & ASSIGNED != 0)
                || (parameter_visible && flags & PARAM_WRITE != 0)
            {
                escape_writes.push(name);
                parent_flags |= ASSIGNED;
            }
            if parent_flags != 0 {
                parent.mark(name, parent_flags);
            }
        }
        parent.facts.nested_eval |= escape_eval;
        if frame.kind == FrameKind::Arrow {
            // An arrow uses its enclosing activation. Propagate reads once
            // at scope exit. Even apply inside the arrow needs the object.
            if !parent.in_field_value && frame.facts.uses_arguments() {
                parent.facts.arguments_reads += frame.facts.arguments_reads;
                parent.facts.arguments_escapes = true;
            }
            let outer = &mut parent.facts.receiver;
            let inner = &frame.facts.receiver;
            outer.needs_home |= inner.needs_home;
            outer.captures_this |= inner.captures_this;
            outer.reads_dot_arguments |= inner.reads_dot_arguments;
        }
        frame.facts.escape = IdSet::from_unsorted(escape);
        frame.facts.escape_writes = IdSet::from_unsorted(escape_writes);
        frame.facts.assigned = IdSet::from_unsorted(assigned);
        frame.facts.inner = IdSet::from_unsorted(inner);
        frame.facts.escape_eval = escape_eval;
        frame.facts.range = range;
        self.facts
            .scopes
            .insert(frame.key, std::mem::take(&mut frame.facts));
        self.recycle(frame);
    }

    fn note_await(&mut self) {
        let frame = self.top();
        if frame.kind == FrameKind::Unit && !frame.in_field_value {
            self.facts.top_level_await = true;
        }
    }

    /// A frame for a new scope, reusing a finished frame's name table.
    fn fresh_frame(&mut self, kind: FrameKind, key: usize) -> Frame {
        match self.spare_frames.pop() {
            Some(mut frame) => {
                frame.kind = kind;
                frame.key = key;
                frame
            }
            None => Frame::new(kind, key),
        }
    }

    /// Return a finished frame's name table, emptied, for the next scope.
    fn recycle(&mut self, mut frame: Frame) {
        frame.names.clear();
        frame.grouped_initializers.clear();
        frame.class_depth = 0;
        frame.in_field_value = false;
        frame.field_depth = 0;
        frame.in_params = false;
        self.spare_frames.push(frame);
    }

    fn note_arguments_escape(&mut self) {
        let frame = self.top();
        if !frame.in_field_value {
            frame.facts.arguments_escapes = true;
        }
    }

    fn note_write(&mut self, name: &str, at: u32) {
        let id = self.facts.intern(name);
        self.record_write(id, at);
    }

    fn record_write(&mut self, id: NameId, at: u32) {
        self.facts.writes.push((id, at));
        let frame = self.top();
        frame.grouped_initializers.remove(&id);
        frame.mark(id, ASSIGNED);
    }
}

/// Run a hook of the unit's early-error passes, when the walk carries them.
macro_rules! early {
    ($self:ident, $pass:ident . $hook:ident ( $($arg:expr),* )) => {
        if let Some(early) = $self.early.as_mut() {
            early.$pass.$hook($($arg),*);
        }
    };
}

impl<'a> Builder<'_, 'a> {
    fn visit_field(
        &mut self,
        decorators: &oxc_allocator::Vec<'a, oxc_ast::ast::Decorator<'a>>,
        key: &oxc_ast::ast::PropertyKey<'a>,
        annotation: Option<&oxc_ast::ast::TSTypeAnnotation<'a>>,
        value: Option<&Expression<'a>>,
    ) {
        self.top().field_depth += 1;
        self.visit_decorators(decorators);
        self.visit_property_key(key);
        if let Some(annotation) = annotation {
            self.visit_ts_type_annotation(annotation);
        }
        if let Some(value) = value {
            early!(self, strict.enter_property_definition_value());
            // A field initializer has its own home. Its key above does not.
            let outer = std::mem::take(&mut self.top().facts.receiver);
            let in_field = std::mem::replace(&mut self.top().in_field_value, true);
            self.visit_expression(value);
            self.top().in_field_value = in_field;
            self.top().facts.receiver = outer;
            early!(self, strict.leave_property_definition_value());
        }
        self.top().field_depth -= 1;
    }
}

impl<'a> Visit<'a> for Builder<'_, 'a> {
    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        if let Some(module) = &mut self.module {
            module.edges.nested_statement(stmt);
        }
        walk::walk_statement(self, stmt);
    }

    fn visit_label_identifier(&mut self, it: &oxc_ast::ast::LabelIdentifier<'a>) {
        if let Some(module) = &mut self.module {
            module.edges.visit_label_identifier(it);
        }
    }

    fn visit_import_expression(&mut self, it: &oxc_ast::ast::ImportExpression<'a>) {
        if let Some(module) = &mut self.module {
            module.edges.dynamic_import(it);
        }
        walk::walk_import_expression(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {
        let method = self
            .method_value
            .filter(|(start, _)| *start == it.span.start)
            .map(|(_, kind)| kind);
        let formals = crate::Formals::analyze(
            &it.params,
            it.body
                .as_ref()
                .is_some_and(|body| body.has_use_strict_directive()),
            method.is_some(),
            &mut self.facts,
            self.early.as_mut(),
        );
        early!(self, strict.enter_function(it, method, &formals));
        early!(self, blocks.enter_function());
        if let Some(id) = &it.id {
            self.visit_binding_identifier(id);
            self.own(&id.name);
            if it.is_declaration() {
                self.note_write(&id.name, id.span.start);
            }
        }
        // A body-less declaration (an overload signature) has no runtime scope.
        if let Some(body) = it.body.as_deref() {
            let skipped = self
                .skips
                .and_then(|skips| skips.get(it.span.start))
                .map(|facts| (it.span.start, facts));
            let blank = if method.is_some() || self.facts.eager_functions.contains(&it.span.start) {
                None
            } else {
                crate::preparse::blank_range(body)
            };
            self.walk_callable(
                Target::Function(it),
                formals,
                crate::body::Body::Block(body),
                blank,
                skipped,
            );
        }
        early!(self, blocks.leave_label_scope());
        early!(self, strict.leave_function(it));
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        let formals = crate::Formals::analyze(
            &it.params,
            it.body.has_use_strict_directive(),
            true,
            &mut self.facts,
            self.early.as_mut(),
        );
        early!(self, strict.enter_arrow_function_expression(it, &formals));
        early!(self, blocks.enter_arrow_function_expression(it));
        self.walk_callable(
            Target::Arrow(it),
            formals,
            crate::body::Body::Arrow(&it.body),
            None,
            None,
        );
        early!(self, blocks.leave_label_scope());
        early!(self, strict.leave_arrow_function_expression(it));
    }

    fn visit_function_body(&mut self, it: &oxc_ast::ast::FunctionBody<'a>) {
        self.list(&it.statements, Kind::Body);
    }

    fn visit_method_definition(&mut self, it: &oxc_ast::ast::MethodDefinition<'a>) {
        let outer = self.method_value.replace((it.value.span.start, it.kind));
        walk::walk_method_definition(self, it);
        self.method_value = outer;
    }

    fn visit_object_expression(&mut self, it: &oxc_ast::ast::ObjectExpression<'a>) {
        early!(self, strict.enter_object_expression(it));
        // The method frame closes while visiting its property. Record the
        // result here so both forms of object lowering share one decision.
        use oxc_ast::ast::ObjectPropertyKind;
        let mut needs_home = false;
        for property in &it.properties {
            self.visit_object_property_kind(property);
            if !needs_home
                && let ObjectPropertyKind::ObjectProperty(p) = property
                && (p.method || p.kind != oxc_ast::ast::PropertyKind::Init)
                && let Expression::FunctionExpression(function) = &p.value
                && let Some(body) = function.body.as_deref()
            {
                needs_home = self
                    .facts
                    .function(crate::body::Body::Block(body))
                    .receiver
                    .needs_home;
            }
        }
        if needs_home {
            self.facts.object_homes.insert(it.span.start);
        }
    }

    fn visit_object_property(&mut self, it: &oxc_ast::ast::ObjectProperty<'a>) {
        self.visit_property_key(&it.key);
        let outer = self.method_value;
        if (it.method || it.kind != oxc_ast::ast::PropertyKind::Init)
            && let Expression::FunctionExpression(function) = &it.value
        {
            self.method_value = Some((
                function.span.start,
                oxc_ast::ast::MethodDefinitionKind::Method,
            ));
        }
        self.visit_expression(&it.value);
        self.method_value = outer;
    }

    fn visit_new_expression(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
        if let Some(start) = immediate_function(&it.callee) {
            self.facts.eager_functions.insert(start);
        }
        early!(self, blocks.enter_new_expression(it));
        walk::walk_new_expression(self, it);
    }

    fn visit_static_block(&mut self, it: &oxc_ast::ast::StaticBlock<'a>) {
        early!(self, strict.enter_static_block());
        early!(self, blocks.enter_static_block());
        let frame = self.fresh_frame(
            FrameKind::StaticBlock,
            std::ptr::from_ref(&it.body) as usize,
        );
        self.frames.push(frame);
        self.list(&it.body, Kind::Body);
        self.exit((it.span.start, it.span.end));
        early!(self, blocks.leave_label_scope());
        early!(self, strict.leave_static_block());
    }

    fn visit_class(&mut self, it: &Class<'a>) {
        self.captures_with = true;
        early!(self, strict.enter_class());
        if let Some(id) = &it.id {
            self.own(&id.name);
        }
        self.top().class_depth += 1;
        self.visit_decorators(&it.decorators);
        if let Some(id) = &it.id {
            self.visit_binding_identifier(id);
        }
        if let Some(type_parameters) = &it.type_parameters {
            self.visit_ts_type_parameter_declaration(type_parameters);
        }
        if let Some(heritage) = &it.heritage {
            self.visit_class_heritage(heritage);
        }
        self.visit_ts_class_implements_list(&it.implements);
        early!(self, strict.enter_class_body(it));
        self.visit_class_body(&it.body);
        early!(self, strict.leave_class_body());
        self.top().class_depth -= 1;
        early!(self, strict.leave_class());
    }

    fn visit_property_definition(&mut self, it: &oxc_ast::ast::PropertyDefinition<'a>) {
        self.visit_field(
            &it.decorators,
            &it.key,
            it.type_annotation.as_deref(),
            it.value.as_ref(),
        );
    }

    fn visit_accessor_property(&mut self, it: &oxc_ast::ast::AccessorProperty<'a>) {
        self.visit_field(
            &it.decorators,
            &it.key,
            it.type_annotation.as_deref(),
            it.value.as_ref(),
        );
    }

    fn visit_binding_identifier(&mut self, it: &oxc_ast::ast::BindingIdentifier<'a>) {
        if let Some(module) = &mut self.module {
            module.edges.visit_binding_identifier(it);
        }
        early!(self, strict.enter_binding_identifier(it));
    }

    fn visit_variable_declaration(&mut self, it: &oxc_ast::ast::VariableDeclaration<'a>) {
        if it.kind == oxc_ast::ast::VariableDeclarationKind::AwaitUsing {
            self.note_await();
        }
        let lexical = matches!(
            it.kind,
            oxc_ast::ast::VariableDeclarationKind::Let
                | oxc_ast::ast::VariableDeclarationKind::Const
        );
        let clause = self.lexical_clause.take();
        let iteration = std::mem::take(&mut self.iteration_write);
        let constant = !matches!(it.kind, oxc_ast::ast::VariableDeclarationKind::Let);
        let var = it.kind.is_var();
        for it in &it.declarations {
            for_each_bound_identifier(&it.id, &mut |name, span| {
                if lexical
                    && name == "let"
                    && let Some(early) = &mut self.early
                {
                    early.declaration_error(
                        "LEXICAL_BINDING_NAMED_LET",
                        name,
                        "is reserved in a lexical declaration",
                        Some(span),
                    );
                }
                let id = self.facts.intern(name);
                let frame = self.top();
                if frame.class_depth == 0 {
                    frame.facts.own.push(id);
                }
                if matches!(clause, Some((_, true)))
                    && let Some(module) = &mut self.module
                {
                    module.export_local(name);
                }
                if var {
                    self.top().mark(id, VAR);
                    self.record_var(id, span, false);
                } else if let Some((clause, _)) = clause {
                    self.lexical(id, span, constant, clause);
                }
                if iteration || it.init.is_some() {
                    self.record_write(id, it.span.start);
                }
            });
            self.visit_variable_declarator(it);
        }
    }

    fn visit_variable_declarator(&mut self, it: &oxc_ast::ast::VariableDeclarator<'a>) {
        walk::walk_variable_declarator(self, it);
        // Keep a grouped initializer cold until this frame also calls its name.
        if let (
            BindingPattern::BindingIdentifier(binding),
            Some(Expression::ParenthesizedExpression(group)),
        ) = (&it.id, &it.init)
            && let Some(start) = immediate_function(&group.expression)
            && let Some(&node) = self.facts.function_by_start.get(&start)
        {
            let name = self.facts.intern(&binding.name);
            self.top().grouped_initializers.insert(name, node);
        }
    }

    fn visit_block_statement(&mut self, it: &oxc_ast::ast::BlockStatement<'a>) {
        self.list(&it.body, Kind::Block);
    }

    fn visit_switch_statement(&mut self, it: &oxc_ast::ast::SwitchStatement<'a>) {
        self.visit_expression(&it.discriminant);
        self.open(declarations::key(&it.cases), Kind::Switch);
        for (index, case) in it.cases.iter().enumerate() {
            if let Some(test) = &case.test {
                self.visit_expression(test);
            }
            self.walk_list(&case.consequent, index as u32);
        }
        self.close();
    }

    fn visit_if_statement(&mut self, it: &oxc_ast::ast::IfStatement<'a>) {
        early!(self, strict.enter_if_statement(it));
        self.visit_expression(&it.test);
        for branch in std::iter::once(&it.consequent).chain(it.alternate.iter()) {
            if matches!(branch, Statement::FunctionDeclaration(_)) {
                self.list(std::slice::from_ref(branch), Kind::Block);
            } else {
                self.visit_statement(branch);
            }
        }
    }

    fn visit_while_statement(&mut self, it: &oxc_ast::ast::WhileStatement<'a>) {
        early!(self, strict.enter_while_statement(it));
        walk::walk_while_statement(self, it);
    }

    fn visit_do_while_statement(&mut self, it: &oxc_ast::ast::DoWhileStatement<'a>) {
        early!(self, strict.enter_do_while_statement(it));
        walk::walk_do_while_statement(self, it);
    }

    fn visit_for_statement(&mut self, it: &oxc_ast::ast::ForStatement<'a>) {
        early!(self, strict.enter_for_statement(it));
        let scope = matches!(&it.init,
            Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(decl)) if self.head(decl, false));
        walk::walk_for_statement(self, it);
        if scope {
            self.close();
        }
    }

    fn visit_for_in_statement(&mut self, it: &oxc_ast::ast::ForInStatement<'a>) {
        let scope = matches!(&it.left,
            oxc_ast::ast::ForStatementLeft::VariableDeclaration(decl) if self.head(decl, true));
        early!(self, strict.enter_for_in_statement(it));
        walk::walk_for_in_statement(self, it);
        if scope {
            self.close();
        }
    }

    fn visit_for_of_statement(&mut self, it: &oxc_ast::ast::ForOfStatement<'a>) {
        let scope = matches!(&it.left,
            oxc_ast::ast::ForStatementLeft::VariableDeclaration(decl) if self.head(decl, true));
        if it.r#await {
            self.note_await();
        }
        early!(self, strict.enter_for_of_statement(it));
        walk::walk_for_of_statement(self, it);
        if scope {
            self.close();
        }
    }

    fn visit_labeled_statement(&mut self, it: &oxc_ast::ast::LabeledStatement<'a>) {
        early!(self, strict.enter_labeled_statement(it));
        early!(self, blocks.enter_labeled_statement(it));
        walk::walk_labeled_statement(self, it);
        early!(self, blocks.leave_labeled_statement(it));
    }

    fn visit_with_statement(&mut self, it: &oxc_ast::ast::WithStatement<'a>) {
        early!(self, strict.enter_with_statement(it));
        early!(self, blocks.enter_with_statement(it));
        self.visit_expression(&it.object);
        let outer = std::mem::take(&mut self.captures_with);
        // Even an otherwise direct apply can resolve arguments on the object.
        let forwarded = self.top().facts.forwarded_reads;
        self.visit_statement(&it.body);
        self.top().facts.forwarded_reads = forwarded;
        if self.captures_with {
            self.facts.captured_with.insert(it.span.start);
        }
        self.captures_with |= outer;
    }

    fn visit_catch_clause(&mut self, it: &oxc_ast::ast::CatchClause<'a>) {
        let simple = it
            .param
            .as_ref()
            .is_some_and(|p| matches!(p.pattern, BindingPattern::BindingIdentifier(_)));
        self.open(std::ptr::from_ref(it) as usize, Kind::Catch { simple });
        if let Some(param) = &it.param {
            self.visit_catch_parameter(param);
        }
        self.walk_list(&it.body.body, 0);
        self.close();
    }

    fn visit_simple_assignment_target(&mut self, it: &oxc_ast::ast::SimpleAssignmentTarget<'a>) {
        match it {
            oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => {
                self.note_write(&id.name, id.span.start);
                early!(self, strict.check_assignment_identifier(id));
            }
            _ => {
                if it
                    .as_member_expression()
                    .is_some_and(|member| is_arguments(member.object()))
                {
                    self.note_arguments_escape();
                }
            }
        }
        walk::walk_simple_assignment_target(self, it);
    }

    fn visit_assignment_target_property_identifier(
        &mut self,
        it: &oxc_ast::ast::AssignmentTargetPropertyIdentifier<'a>,
    ) {
        self.note_write(&it.binding.name, it.binding.span.start);
        early!(self, strict.check_assignment_identifier(&it.binding));
        walk::walk_assignment_target_property_identifier(self, it);
    }

    fn visit_unary_expression(&mut self, it: &oxc_ast::ast::UnaryExpression<'a>) {
        if it.operator == oxc_syntax::operator::UnaryOperator::Delete
            && member_of_arguments(&it.argument)
        {
            self.note_arguments_escape();
        }
        early!(self, strict.enter_unary_expression(it));
        walk::walk_unary_expression(self, it);
    }

    fn visit_yield_expression(&mut self, it: &oxc_ast::ast::YieldExpression<'a>) {
        let frame = self.top();
        if frame.in_params && std::mem::take(&mut frame.forbid_yield) {
            let arrow = frame.kind == FrameKind::Arrow;
            early!(self, strict.parameter_yield(it.span, arrow));
        }
        walk::walk_yield_expression(self, it);
    }

    fn visit_await_expression(&mut self, it: &oxc_ast::ast::AwaitExpression<'a>) {
        let frame = self.top();
        if frame.in_params && std::mem::take(&mut frame.forbid_await) {
            let arrow = frame.kind == FrameKind::Arrow;
            early!(self, strict.parameter_await(it.span, arrow));
        }
        self.note_await();
        early!(self, blocks.enter_await_expression(it));
        walk::walk_await_expression(self, it);
    }

    fn visit_tagged_template_expression(
        &mut self,
        it: &oxc_ast::ast::TaggedTemplateExpression<'a>,
    ) {
        if member_of_arguments(&it.tag) {
            self.note_arguments_escape();
        }
        walk::walk_tagged_template_expression(self, it);
    }

    fn visit_catch_parameter(&mut self, it: &oxc_ast::ast::CatchParameter<'a>) {
        for_each_bound_identifier(&it.pattern, &mut |name, span| {
            let id = self.facts.intern(name);
            self.catch_binding(id, span);
            if self.top().class_depth == 0 {
                self.top().facts.own.push(id);
            }
        });
        walk::walk_catch_parameter(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if let Some(module) = &mut self.module {
            module.edges.visit_identifier_reference(it);
        }
        early!(self, strict.enter_identifier_reference(it));
        let id = self.facts.intern_ident(it.name);
        self.facts.reference(id, it.span.start);
        let frame = self.top();
        let flags = if frame.field_depth > 0 {
            REFERENCED | NESTED_REFERENCE
        } else {
            REFERENCED
        };
        frame.mark(id, flags);
        if id == ARGUMENTS {
            let member_read = self.arguments_read.take() == Some(it.span.start);
            let frame = self.top();
            if !frame.in_field_value {
                frame.facts.arguments_reads += 1;
                frame.facts.arguments_escapes |= !member_read;
            }
        }
    }

    fn visit_call_expression(&mut self, it: &oxc_ast::ast::CallExpression<'a>) {
        let frame = self.top();
        if frame.kind == FrameKind::Function
            && !frame.in_params
            && frame.class_depth == 0
            && crate::calls::forwarded_apply(it).is_some()
        {
            frame.facts.forwarded_reads += 1;
        }
        // This selects when to compile the literal. The emitted call still
        // resolves the live method and evaluates its arguments normally.
        let target = match it.callee.get_inner_expression() {
            Expression::StaticMemberExpression(member)
                if matches!(member.property.name.as_str(), "call" | "apply") =>
            {
                &member.object
            }
            other => other,
        };
        if let Some(start) = immediate_function(target) {
            self.facts.eager_functions.insert(start);
        } else if let Expression::Identifier(binding) = target.get_inner_expression()
            && !self.top().grouped_initializers.is_empty()
            && let Some(name) = self.facts.id_of(binding.name.as_str())
            && let Some(index) = self.top().grouped_initializers.remove(&name)
        {
            let node = &mut self.facts.functions[index as usize];
            node.blank = None;
            self.facts.eager_functions.insert(node.span.0);
        }
        // A method called on `arguments` receives it as `this`.
        if member_of_arguments(&it.callee) {
            self.note_arguments_escape();
        }
        if crate::calls::is_direct_eval(&it.callee, it.optional) {
            self.captures_with = true;
            self.facts.evals.push(it.span.start);
            let frame = self.top();
            frame.facts.nested_eval = true;
            frame.facts.receiver.needs_home = true;
            frame.facts.receiver.captures_this = true;
            if frame.class_depth == 0 {
                if frame.in_params {
                    frame.facts.params_eval = true;
                } else {
                    frame.facts.body_eval = true;
                }
            }
        }
        early!(self, strict.enter_call_expression(it));
        walk::walk_call_expression(self, it);
    }

    fn visit_new_target(&mut self, it: &oxc_ast::ast::NewTarget) {
        early!(self, strict.enter_new_target(it));
    }

    fn visit_this_expression(&mut self, _: &oxc_ast::ast::ThisExpression) {
        let frame = self.top();
        frame.facts.receiver.captures_this |= frame.kind == FrameKind::Arrow;
    }

    fn visit_super(&mut self, it: &oxc_ast::ast::Super) {
        let frame = self.top();
        frame.facts.receiver.needs_home = true;
        frame.facts.receiver.captures_this |= frame.kind == FrameKind::Arrow;
        early!(self, strict.enter_super(it));
    }

    fn visit_private_field_expression(&mut self, it: &oxc_ast::ast::PrivateFieldExpression<'a>) {
        early!(self, strict.enter_private_field_expression(it));
        walk::walk_private_field_expression(self, it);
    }

    fn visit_private_in_expression(&mut self, it: &oxc_ast::ast::PrivateInExpression<'a>) {
        early!(self, strict.enter_private_in_expression(it));
        walk::walk_private_in_expression(self, it);
    }

    fn visit_numeric_literal(&mut self, it: &oxc_ast::ast::NumericLiteral<'a>) {
        early!(self, strict.enter_numeric_literal(it));
    }

    fn visit_string_literal(&mut self, it: &oxc_ast::ast::StringLiteral<'a>) {
        early!(self, strict.enter_string_literal(it));
    }

    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if it.property.name == "arguments" {
            self.top().facts.receiver.reads_dot_arguments = true;
        }
        if it.property.name == "length" && is_arguments(&it.object) {
            self.arguments_read = Some(it.object.span().start);
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_computed_member_expression(
        &mut self,
        it: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if matches!(&it.expression, Expression::StringLiteral(key) if key.value == "arguments") {
            self.top().facts.receiver.reads_dot_arguments = true;
        }
        // Length is initially own. Index zero is own whenever *any*
        // formal is mapped. For every other index a shorter call can run
        // a prototype getter with this object and mutate a live formal.
        let local_read = match &it.expression {
            Expression::NumericLiteral(key) => key.value == 0.0,
            Expression::StringLiteral(key) => key.value == "length" || key.value == "0",
            _ => false,
        };
        if local_read && is_arguments(&it.object) {
            self.arguments_read = Some(it.object.span().start);
        }
        walk::walk_computed_member_expression(self, it);
    }
}

/// The span start of a function expression the compiler runs eagerly where
/// it stands (called, constructed or parenthesized), looking through
/// parentheses and TypeScript wrappers.
fn immediate_function(expr: &Expression<'_>) -> Option<u32> {
    match expr.get_inner_expression() {
        Expression::FunctionExpression(function) => Some(function.span.start),
        Expression::ArrowFunctionExpression(arrow) => Some(arrow.span.start),
        _ => None,
    }
}

fn is_arguments(expr: &Expression<'_>) -> bool {
    matches!(expr.without_parentheses(), Expression::Identifier(id) if id.name == "arguments")
}

/// A member access on `arguments`, possibly parenthesized or optional.
fn member_of_arguments(expr: &Expression<'_>) -> bool {
    let expr = expr.without_parentheses();
    let member = match expr {
        Expression::ChainExpression(chain) => chain.expression.as_member_expression(),
        _ => expr.as_member_expression(),
    };
    member.is_some_and(|member| is_arguments(member.object()))
}
