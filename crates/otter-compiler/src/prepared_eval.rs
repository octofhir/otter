//! Source syntax and binding facts available during a synchronous eval turn.
//!
//! # Contents
//! - `compile_prepared` can keep one parse and its capture analysis.
//! - `lower_cached` reads one indexed node by its parser range and form.
//! - The capture walk records arena references in function-index order.
//!
//! # Invariants
//! - One bounded arena per compiler thread is retained, only for an active
//!   source scope. Its cleanup releases the arena and binding facts on
//!   normal completion, a compilation/linking failure or an unwind.
//! - The AST owns the same admitted source the VM lends back to a first
//!   call. Identical text in another allocation is insufficient.
//! - The compiler still lowers against the closure's live context chain.
//!   Reusing the AST changes neither the scope owner nor source coordinates.
//!
//! # See also
//! - `crate::lazy` owns function-body lowering and the ordinary reparse
//!   used after the source's synchronous execution scope has ended.

use std::cell::RefCell;
use std::rc::Rc;

use crate::entry::ProgramParts;
use otter_bytecode::{LazyCompileRequest, LazyFunction};
use otter_resource::SharedSource;
use otter_syntax::{ProgramStorage, SourceGoal};
use self_cell::self_cell;

use crate::capture::CaptureFacts;
use crate::lazy::Target;
use crate::{BytecodeModule, CompileError, SyntaxSourceKind};

const MAX_SOURCE_BYTES: usize = 128 * 1024;
const MAX_ARENA_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(super) struct EvalFunctions<'a> {
    pub(super) targets: Vec<Target<'a, 'a>>,
    pub(super) captures: Option<Rc<CaptureFacts>>,
}

self_cell!(
    struct CachedEval {
        owner: ProgramStorage,
        #[covariant]
        dependent: EvalFunctions,
    }
);

thread_local! {
    static CACHED: RefCell<Option<CachedEval>> = const { RefCell::new(None) };
}

pub(super) fn compile_prepared(
    source: &SharedSource,
    release: &mut Option<fn(&SharedSource)>,
    kind: SyntaxSourceKind,
    compile: impl FnOnce(ProgramParts<'_, '_>) -> Result<BytecodeModule, CompileError>,
) -> Option<Result<BytecodeModule, CompileError>> {
    if source.len() > MAX_SOURCE_BYTES {
        return None;
    }
    CACHED.take();
    let mut result = None;
    let cached = CachedEval::try_new(ProgramStorage::new(source.clone()), |storage| {
        let program = storage.parse(kind, SourceGoal::Script).ok_or(())?;
        let mut functions = EvalFunctions::default();
        let mut parts = ProgramParts::of(&program);
        parts.prepared = Some(&mut functions);
        result = Some(compile(parts));
        Ok::<_, ()>(functions)
    });
    if let Ok(cached) = cached
        && matches!(result, Some(Ok(_)))
        && cached.borrow_dependent().captures.is_some()
        && cached.borrow_owner().arena_capacity() <= MAX_ARENA_BYTES
    {
        *release = Some(release_source);
        CACHED.replace(Some(cached));
    }
    result
}

fn release_source(source: &SharedSource) {
    let _ = CACHED.try_with(|cached| {
        let mut cached = cached.borrow_mut();
        if cached
            .as_ref()
            .is_some_and(|entry| entry.borrow_owner().owns(source))
        {
            cached.take();
        }
    });
}

pub(super) fn lower_cached(
    request: &LazyCompileRequest<'_>,
    lazy: LazyFunction,
    kind: SyntaxSourceKind,
) -> Option<Result<BytecodeModule, CompileError>> {
    if lazy.module_goal || !matches!(kind, SyntaxSourceKind::JavaScript) {
        return None;
    }
    CACHED.with_borrow(|cached| {
        let cached = cached.as_ref()?;
        if !cached.borrow_owner().owns(request.source) {
            return None;
        }
        let functions = cached.borrow_dependent();
        let captures = functions.captures.as_ref()?;
        let index = captures.function_index(lazy.range)?;
        let target = *functions.targets.get(index)?;
        if matches!(target, Target::Arrow(_)) != request.function.is_arrow {
            return None;
        }
        Some(crate::lazy::lower_target(
            target,
            request,
            lazy,
            kind,
            Rc::clone(captures),
            None,
            None,
        ))
    })
}
