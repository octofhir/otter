//! Eval execution and canonical native Function construction.
//!
//! Eval dispatch and the resolved native Function constructor recurse through
//! the VM compiler/runtime path while retaining their caller's roots.
//!
//! # Contents
//! - Indirect eval and host Script execution on the active stack.
//! - `Function` argument coercion and a single source with an explicit parameter boundary.
//! - [`EmbeddedCommonJs`] / [`CommonJsBody`] — the two origins of a CommonJS
//!   wrapper: a file body wrapped and compiled now, or a builtin compiled at
//!   product build time.
//!
//! # Invariants
//! - The compiler hook receives one goal and borrows direct caller facts.
//! - Direct eval returns a value. The caller owns register publication and PC.
//! - Function construction completes through the ordinary native call owner.
//! - Compiled eval / `new Function` modules link into the
//!   interpreter's code space, so escaping closures and classes keep
//!   resolvable global function ids.
//! - Each retained dynamic body carries its own immutable admitted source;
//!   reused eval/CommonJS URLs never replace earlier live source text.
//! - An embedded builtin registers its program-image wrapper text without a
//!   copy, and its bytecode reaches linking only through the host's
//!   verifier (or the host's own compiler).
//! - Per-argument coercion re-reads each value from its GC-visited
//!   slot (frame register / native argument storage) because user
//!   `toString` can move the heap.
//! - Strict-mode eval inherits the caller function strictness.
//! - Direct eval re-enters above an activation floor on the caller's stack;
//!   caller frames remain traced and cannot be consumed by nested dispatch.
//! - Direct eval compiles against the caller's context chain
//!   ([`otter_bytecode::EvalCallerChain`]) and runs its `<main>` as a SELF
//!   closure over the caller's innermost context, read back from its traced
//!   register after compilation and linking. Bindings a sloppy eval creates
//!   land in the var-scope context's eval extension through the body's own
//!   `DeclareEvalVar`; the runtime adopts nothing.
//! - Eval and Function lend one admitted source to the compiler and linked
//!   code. Optional parser state lasts for that execution scope, even on a
//!   link or execution error; escaping closures still carry ordinary lazy
//!   records and reparse on their first later call.
//! - Every other compiled `<main>` (indirect eval, host scripts, `Function`,
//!   the CommonJS wrapper) runs as a SELF closure over no context.
//!
//! # See also
//! - [`crate::code_space`]
//! - [`crate::ExecutionContext`]

use crate::ValueWindow;
use crate::activation_stack::ActivationStack;
use crate::runtime_activation::CommittedValueError;
use otter_bytecode::{EvalFlags, EvalGoal};
use otter_resource::{CompileSource, SharedSource, SourceCompileScope};
use smallvec::SmallVec;

use crate::{ExecutionContext, Interpreter, Value, VmError, abstract_ops, read_register};

/// Mutually exclusive requests to the host compilation hook.
#[derive(Debug, Clone, Copy)]
pub enum EvalCompileOptions<'a> {
    /// Eval and constructed functions use the caller facts of their goal.
    Eval(EvalGoal<'a>),
    /// Host ScriptEvaluation, including `$262.evalScript`.
    Script,
    /// A file wrapped at run time.
    CommonJsFile {
        /// Canonical file URL.
        url: &'a str,
        /// Language of the wrapped body.
        kind: otter_bytecode::SourceKind,
    },
    /// A wrapper already compiled into the product image.
    Embedded(&'static EmbeddedCommonJs),
}

/// §20.2.1.1.1 CreateDynamicFunction `kind` parameter: which function
/// goal symbol the synthesised source compiles under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum DynamicFunctionKind {
    /// `Function(...)` — `normal`.
    Normal,
    /// `%GeneratorFunction%(...)` — `generator`.
    Generator,
    /// `%AsyncFunction%(...)` — `async`.
    Async,
    /// `%AsyncGeneratorFunction%(...)` — `async-generator`.
    AsyncGenerator,
}

impl DynamicFunctionKind {
    pub(crate) fn source_prefix(self) -> &'static str {
        match self {
            Self::Normal => "function",
            Self::Generator => "function*",
            Self::Async => "async function",
            Self::AsyncGenerator => "async function*",
        }
    }
}

impl Interpreter {
    /// §13.3.6.2 direct-eval identity probe (`SameValue(func, %eval%)`).
    #[inline]
    pub(crate) fn is_eval_intrinsic(&self, value: Value) -> bool {
        value.as_native_function().is_some_and(|native| {
            native.is_static_fn(&self.gc_heap, crate::intrinsics::number::global_eval)
        })
    }

    fn admit_dynamic_source(&self, source: String) -> Result<SharedSource, VmError> {
        SharedSource::admit(&self.resource_account, source)
            .map_err(|error| self.err_owned_source(error))
    }

    /// Compile a JS string and keep its source scope alive through execution.
    /// All ranges continue to index the exact text supplied to the compiler.
    fn link_dynamic_source(
        &mut self,
        text: String,
        options: EvalCompileOptions<'_>,
    ) -> Result<(ExecutionContext, SourceCompileScope), VmError> {
        let text = match SharedSource::try_admit(&self.resource_account, text) {
            Ok(text) => text,
            Err((text, error)) => {
                // A syntax error takes precedence over source retention failure.
                self.compile_eval_source(CompileSource::Borrowed(&text), options)?;
                return Err(self.err_owned_source(error));
            }
        };
        let mut scope = SourceCompileScope::new(text);
        let escaped = crate::wtf16_escape::is_escaped(scope.source());
        let compiled = self.compile_eval_source(scope.input(), options)?;
        let (verified, kept) = match compiled {
            crate::CompiledEvalSource::Verified(module) if !escaped => (module, None),
            other => {
                let (mut module, kept) = other.into_parts();
                if escaped {
                    crate::eval_source::decode_module(&mut module);
                }
                if module.function_source.as_deref() == Some(scope.source().as_ref()) {
                    module.function_source = None;
                }
                let verified = otter_bytecode::VerifiedBytecodeModule::new(module)
                    .map_err(|error| self.err_link(error.into()))?;
                (verified, kept)
            }
        };
        let sources = crate::source_registry::SourceRegistry::for_eval(
            verified.module(),
            scope.source().clone(),
            escaped,
            &self.resource_account,
        )
        .map_err(|error| self.err_resource(error))?;
        let context = self
            .link_evictable_verified_module(verified, sources)
            .map_err(|error| self.err_link(error))?;
        if let Some(kept) = kept {
            self.keep_script_cache(context.module_name(), kept);
        }
        Ok((context, scope))
    }

    /// `Eval dst, src, ctx, flags` — §19.2.1.1 PerformEval with
    /// `direct = true`.
    pub(crate) fn direct_eval_value(
        &mut self,
        context: &ExecutionContext,
        active: &mut crate::activation_stack::DispatchFrame<'_>,
        src_reg: u16,
        ctx_reg: u16,
        flags: i32,
        strict: bool,
    ) -> Result<Value, VmError> {
        let value = read_register(active.frame(), src_reg)?;
        let Some(text) = value.as_string(&self.gc_heap) else {
            return Ok(value);
        };
        let source = crate::eval_source::encode_string(text, &self.gc_heap);
        if is_native_syntax_hint(&source) {
            return Ok(Value::undefined());
        }
        let caller_context = read_register(active.frame(), ctx_reg)?;
        let caller_chain = self.eval_caller_chain(context, caller_context)?;
        self.run_direct_eval(
            source,
            EvalGoal::Direct {
                caller: &caller_chain,
                strict,
                flags: EvalFlags::from_bits(flags),
            },
            ctx_reg,
            active,
        )
    }

    /// Execute a direct eval (§19.2.1.1 PerformEval with `direct = true`).
    ///
    /// The body was compiled against the caller's context chain; its
    /// `<main>` runs as a closure over the caller's innermost context with
    /// the caller's `this` and `new.target`. Declarations reach the caller's
    /// scopes through the body's own context operations.
    fn run_direct_eval(
        &mut self,
        source: String,
        goal: EvalGoal<'_>,
        ctx_reg: u16,
        active: &mut crate::activation_stack::DispatchFrame<'_>,
    ) -> Result<Value, VmError> {
        let (context, _scope) = self.link_dynamic_source(source, EvalCompileOptions::Eval(goal))?;
        let main = context.exec_main();
        // Linking can collect: the caller context is read back from its
        // traced register only now.
        let caller_context = read_register(active.frame(), ctx_reg)?;
        crate::context_ops::context_operand(caller_context)?;
        let self_value = self.main_self_closure(&context, main.id, caller_context)?;
        let entry_this = active.frame().this_value();
        // §13.3.3 — `new.target` in the eval body reads the caller
        // frame's value (direct eval is contained in function code).
        // Class field initializers observe `undefined` (§15.7.10).
        let caller_new_target = if goal.flags().in_class_field_initializer {
            Value::undefined()
        } else {
            active.frame().new_target()
        };
        let mut entry = crate::PreparedCall::for_code_block(main, None, self_value, entry_this);
        entry.set_new_target(caller_new_target);
        self.run_nested_entry(&context, active.stack(), entry)
    }

    /// Execute `source` as an ECMAScript *Script* in the current
    /// realm (§16.1.6 ScriptEvaluation) — the host API behind
    /// `$262.evalScript`. Native bindings already on a runtime turn use
    /// [`crate::NativeCtx::run_host_script`] to retain their caller stack.
    ///
    /// # Errors
    /// - [`VmError::SyntaxError`] when parsing / compilation fail.
    pub fn run_host_script(&mut self, source: &Value) -> Result<Value, VmError> {
        crate::NativeCtx::with_host_context(
            self,
            crate::NativeCallInfo::default_call(),
            None,
            |ctx| {
                ctx.with_turn_parts(|interp, stack| interp.run_host_script_on_stack(stack, source))
            },
        )
    }

    pub(crate) fn run_host_script_on_stack(
        &mut self,
        stack: &mut ActivationStack,
        source: &Value,
    ) -> Result<Value, VmError> {
        self.run_eval(stack, source, EvalCompileOptions::Script)
    }

    /// Execute `eval(source)` per §19.4.1.1 indirect-eval semantics:
    /// parse + compile via the embedder hook, then run `<main>` above an
    /// activation floor on the current rooted runtime turn. Caller-owned frames
    /// remain in place and are released only down to that floor.
    ///
    /// # Errors
    /// - [`VmError::SyntaxError`] when no eval hook is installed or
    ///   parsing / compilation fail.
    pub(crate) fn run_eval(
        &mut self,
        stack: &mut ActivationStack,
        value: &Value,
        options: EvalCompileOptions<'_>,
    ) -> Result<Value, VmError> {
        let Some(s) = value.as_string(&self.gc_heap) else {
            // Per §19.4.1.1 step 4, eval'd non-strings are returned
            // unchanged — `eval(42) === 42`.
            return Ok(*value);
        };
        let source = crate::eval_source::encode_string(s, &self.gc_heap);
        if !matches!(options, EvalCompileOptions::Script) && is_native_syntax_hint(&source) {
            return Ok(Value::undefined());
        }
        let (context, _scope) = self.link_dynamic_source(source, options)?;
        let main = context.exec_main();
        let entry = self.script_entry(&context, main)?;
        let value = self.run_nested_entry(&context, stack, entry)?;
        if main.is_async {
            self.finish_async_entry(value).map_err(|(error, _)| error)
        } else {
            Ok(value)
        }
    }

    /// The synthesized expression returns a fresh function, even when its
    /// source chunk came from the dynamic function cache.
    fn run_function_expression(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
    ) -> Result<Value, VmError> {
        let main = context.exec_main();
        let self_value = self.main_self_closure(context, main.id, Value::undefined())?;
        let entry = crate::PreparedCall::for_code_block(main, None, self_value, Value::undefined());
        self.run_nested_entry(context, stack, entry)
    }

    /// Build a `Function(args, body)` callable per §20.2.1.1. `args`
    /// must live in GC-visited slots (native-call argument storage or
    /// frame registers) because per-argument coercion can re-enter
    /// user code and move the heap; each iteration re-reads its slot.
    /// The synthesised module links into the interpreter's code space,
    /// so the returned closure's function id resolves from any frame —
    /// no wrapper indirection is needed.
    /// §20.2.1.1.1 CreateDynamicFunction over native-call arguments,
    /// parameterised by function `kind` so `%GeneratorFunction%`,
    /// `%AsyncFunction%`, and `%AsyncGeneratorFunction%` compile their
    /// bodies under the right goal symbol.
    pub(crate) fn build_dynamic_function(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        args: ValueWindow<'_>,
        kind: DynamicFunctionKind,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let arg_handles: SmallVec<[crate::Local<'_>; 8]> = args
                .iter()
                .map(|value| interp.scoped_value(scope, value))
                .collect();
            // Coercion can re-enter user code. Re-read each argument from its
            // moving-GC handle so an earlier conversion cannot stale later
            // constructor arguments.
            let mut parts: Vec<String> = Vec::with_capacity(arg_handles.len());
            for handle in arg_handles {
                let arg = interp.escape_scoped(handle);
                parts.push(interp.function_constructor_arg_to_string(stack, context, &arg)?);
            }
            interp
                .build_dynamic_function_from_parts(stack, parts, kind)
                .map_err(CommittedValueError::JavaScript)
        })
    }

    /// Build a CommonJS module wrapper function and return it as a callable
    /// value:
    ///
    /// ```text
    /// (function (exports, require, module, __filename, __dirname) { <body>
    /// })
    /// ```
    ///
    /// Reentry-safe: like `new Function`, the synthesised body links into the
    /// interpreter's code space (it does NOT go through [`Interpreter::run`],
    /// which swaps `code_space` and is unsafe to call nested), so the returned
    /// closure can be created from inside a native call and invoked through
    /// [`Interpreter::run_callable_sync`]. Used by the runtime CommonJS loader
    /// to execute `require`d modules.
    ///
    /// # Errors
    /// Returns a `VmError` if the body fails to compile (surfaced as a
    /// `SyntaxError`), if embedded bytecode fails host verification, or if
    /// the eval/compiler hook is not installed.
    pub fn create_commonjs_wrapper(
        &mut self,
        stack: &mut ActivationStack,
        module_url: &str,
        body: CommonJsBody<'_>,
    ) -> Result<Value, VmError> {
        // Positions report the file's own lines and columns: the wrapper
        // header is a prologue on line 1, not part of the module text.
        let prologue = otter_bytecode::commonjs::WRAPPER_PREFIX.len() as u32;
        let (compiled, text) = match body {
            CommonJsBody::File { source, kind } => {
                let source = otter_bytecode::commonjs::wrapper_source(source);
                let compiled = self.compile_eval_source(
                    CompileSource::Borrowed(&source),
                    EvalCompileOptions::CommonJsFile {
                        url: module_url,
                        kind,
                    },
                )?;
                (compiled, self.admit_dynamic_source(source)?)
            }
            CommonJsBody::Embedded(unit) => {
                let compiled = self.compile_eval_source(
                    CompileSource::Borrowed(unit.source),
                    EvalCompileOptions::Embedded(unit),
                )?;
                (compiled, SharedSource::from_static(unit.source))
            }
        };
        let sources = crate::source_registry::SourceRegistry::with_prologue(
            module_url.to_owned(),
            text,
            prologue,
            &self.resource_account,
        )
        .map_err(|error| self.err_resource(error))?;
        let verified = match compiled {
            crate::CompiledEvalSource::Verified(verified) => verified,
            crate::CompiledEvalSource::Fresh(module)
            | crate::CompiledEvalSource::Kept { module, .. } => {
                otter_bytecode::VerifiedBytecodeModule::new(module)
                    .map_err(|error| self.err_link(error.into()))?
            }
        };
        // The file cache is keyed by text. A hit can come from a different URL.
        let verified = if verified.module().module == module_url {
            verified
        } else {
            verified.with_module_url(module_url)
        };
        let context = self
            .link_evictable_verified_module(verified, sources)
            .map_err(|error| self.err_link(error))?;
        self.run_function_expression(&context, stack)
    }

    /// §20.2.1.1.1 CreateDynamicFunction steps 7–20: synthesise the
    /// `kind`-prefixed source text, compile through the eval hook, and
    /// return the resulting function value.
    pub(crate) fn build_dynamic_function_from_parts(
        &mut self,
        stack: &mut ActivationStack,
        mut parts: Vec<String>,
        kind: DynamicFunctionKind,
    ) -> Result<Value, VmError> {
        let body = parts.pop().unwrap_or_default();
        let source = crate::dynamic_function_cache::DynamicFunctionSource {
            kind,
            realm: self.active_realm_id,
            params: parts.join(","),
            body,
        };
        let space = crate::gc_trace::HeapRoots::of(&self.gc_heap).code_space();
        let context = match self.dynamic_functions.lookup(&source, space) {
            Some(context) => context,
            None => self.link_dynamic_function(source)?,
        };
        self.run_function_expression(&context, stack)
    }

    /// Compile and link the `kind`-prefixed program of `source`, and cache
    /// the chunk for later calls with the same text.
    fn link_dynamic_function(
        &mut self,
        source: crate::dynamic_function_cache::DynamicFunctionSource,
    ) -> Result<ExecutionContext, VmError> {
        let prefix = source.kind.source_prefix();
        let (params, body) = (&source.params, &source.body);
        // The compiler checks the formal-parameter and body spans against the
        // delimiters we insert. Neither fragment can consume the other.
        let mut text = format!("({prefix} anonymous({params}\n)");
        let parameters_end = text.len();
        text.reserve(body.len() + " {\n\n})".len());
        text.push_str(" {\n");
        text.push_str(body);
        text.push_str("\n})");
        let (context, _scope) = self.link_dynamic_source(
            text,
            EvalCompileOptions::Eval(EvalGoal::Function { parameters_end }),
        )?;
        self.dynamic_functions
            .insert(source, context.function_base());
        Ok(context)
    }

    fn function_constructor_arg_to_string(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        value: &Value,
    ) -> Result<String, CommittedValueError> {
        let primitive = if !value.is_primitive() {
            self.to_primitive_string_hint_sync(stack, context, *value)?
        } else {
            *value
        };
        if let Some(s) = primitive.as_string(&self.gc_heap) {
            // Escaped here rather than after assembly: the surrounding source
            // the caller builds is ASCII punctuation, so escaping each part
            // leaves one consistently escaped program.
            return Ok(crate::eval_source::encode_string(s, &self.gc_heap));
        }
        if primitive.is_symbol() {
            return Err(CommittedValueError::JavaScript(self.err_type(
                ("Cannot convert a Symbol value to a string".to_string()).into(),
            )));
        }
        Ok(primitive.display_string(&self.gc_heap))
    }

    // `to_*` mirrors the spec abstract operation `ToPrimitive` (§7.1.1).
    // The interpreter borrow is `&mut self` because the helper invokes
    // user-defined `toString` / `valueOf`, which can re-enter dispatch.
    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_primitive_string_hint_sync(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        value: Value,
    ) -> Result<Value, CommittedValueError> {
        // §7.1.1 ToPrimitive with hint "string" — must first consult the
        // `@@toPrimitive` method, then fall back to the
        // OrdinaryToPrimitive `toString` / `valueOf` ladder. Delegate to
        // the full implementation so both paths agree.
        self.evaluate_to_primitive(
            stack,
            context,
            &value,
            abstract_ops::ToPrimitiveHint::String,
        )
    }

    fn compile_eval_source(
        &self,
        source: CompileSource<'_>,
        options: EvalCompileOptions<'_>,
    ) -> Result<crate::CompiledEvalSource, VmError> {
        let hook = self.eval_hook.as_ref().ok_or_else(|| {
            self.err_syntax(
                ("eval / new Function are disabled (no compiler hook installed)".to_string())
                    .into(),
            )
        })?;
        let _input = self
            .resource_account
            .reserve_compilation(source.text())
            .map_err(|error| self.err_resource(error))?;
        hook(source, options).map_err(|message| self.err_syntax(message.into()))
    }
}

/// A builtin CommonJS module whose wrapper the product build compiled.
///
/// `source` is exactly [`otter_bytecode::commonjs::wrapper_source`] of the
/// builtin's body, and `bytecode` is the current-codec module the default
/// compiler produced from it, already named `url`. Both live in the program
/// image for the life of the process.
#[derive(Debug, Clone, Copy)]
pub struct EmbeddedCommonJs {
    /// Module URL frames, `__filename`, and `require.cache` report.
    pub url: &'static str,
    /// The complete wrapper text the bytecode was compiled from.
    pub source: &'static str,
    /// Current-codec module the product build compiled from `source` and
    /// verified; it is decoded without repeating the verifier.
    pub bytecode: &'static [u8],
}

/// Where a CommonJS wrapper comes from.
#[derive(Debug, Clone, Copy)]
pub enum CommonJsBody<'a> {
    /// A module body read at run time, wrapped and compiled now.
    File {
        /// File text before the wrapper is added.
        source: &'a str,
        /// Language of the file text.
        kind: otter_bytecode::SourceKind,
    },
    /// A builtin compiled when the product was built.
    Embedded(&'static EmbeddedCommonJs),
}

fn is_native_syntax_hint(source: &str) -> bool {
    let trimmed = source.trim();
    (trimmed.starts_with("%PrepareFunctionForOptimization(")
        || trimmed.starts_with("%OptimizeFunctionOnNextCall("))
        && trimmed.ends_with(')')
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_bytecode::{
        BytecodeModule, Function, Instruction, Op, Operand, SourceKind, SpanEntry,
    };

    fn eval_module(source: &str) -> BytecodeModule {
        let code = match source {
            "ok" => vec![
                Instruction {
                    pc: 0,
                    op: Op::LoadInt32,
                    operands: vec![Operand::Register(0), Operand::Imm32(42)],
                },
                Instruction {
                    pc: 1,
                    op: Op::Return,
                    operands: vec![Operand::Register(0)],
                },
            ],
            "throw" => vec![
                Instruction {
                    pc: 0,
                    op: Op::LoadInt32,
                    operands: vec![Operand::Register(0), Operand::Imm32(91)],
                },
                Instruction {
                    pc: 1,
                    op: Op::Throw,
                    operands: vec![Operand::Register(0)],
                },
            ],
            "invalid" => vec![Instruction {
                pc: 0,
                op: Op::LoadString,
                operands: vec![Operand::Register(0), Operand::ConstIndex(0)],
            }],
            other => panic!("unexpected eval test source: {other}"),
        };
        let spans = code
            .iter()
            .map(|instruction| SpanEntry {
                pc: instruction.pc,
                span: (0, 0),
            })
            .collect();
        BytecodeModule {
            module: "direct-eval-test.js".to_string(),
            template_sites: Vec::new(),
            source_kind: SourceKind::JavaScript,
            functions: vec![Function {
                name: "<main>".into(),
                scratch: 1,
                code: code.into(),
                spans,
                ..Function::default()
            }],
            constants: Vec::new(),
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        }
    }

    #[test]
    fn direct_eval_shared_stack_reclaims_every_nested_completion_path() {
        let chain = otter_bytecode::EvalCallerChain::default();
        let goal = EvalGoal::Direct {
            caller: &chain,
            strict: false,
            flags: EvalFlags::default(),
        };
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        interp.set_eval_hook(Some(std::sync::Arc::new(|source, _| {
            Ok(crate::CompiledEvalSource::Fresh(eval_module(source.text())))
        })));

        // Register 1 holds the caller's (absent) context.
        let caller_function = Function {
            id: 777,
            locals: 2,
            ..Function::default()
        };
        let mut caller = interp
            .test_frame_for_function(&caller_function)
            .expect("caller register window");
        caller.pc = 19;
        caller.registers.set(0, Value::number_i32(7)).unwrap();
        let mut stack = crate::test_support::FrameChainFixture::new();
        stack.push(caller);

        interp.with_runtime_turn(&mut stack, |turn| {
            let (interp, stack) = turn.into_parts();

            assert_eq!(
                interp
                    .run_direct_eval(
                        "ok".into(),
                        goal,
                        1,
                        &mut crate::activation_stack::DispatchFrame::current(stack).unwrap()
                    )
                    .expect("direct eval succeeds"),
                Value::number_i32(42)
            );
            assert_caller_only(interp, stack);

            let thrown = interp
                .run_direct_eval(
                    "throw".into(),
                    goal,
                    1,
                    &mut crate::activation_stack::DispatchFrame::current(stack).unwrap(),
                )
                .expect_err("eval throw escapes its activation floor");
            assert!(matches!(thrown, VmError::Uncaught));
            assert_eq!(
                interp.take_pending_uncaught_throw(),
                Some(Value::number_i32(91))
            );
            assert_caller_only(interp, stack);

            let error = interp
                .run_direct_eval(
                    "invalid".into(),
                    goal,
                    1,
                    &mut crate::activation_stack::DispatchFrame::current(stack).unwrap(),
                )
                .expect_err("invalid bytecode leaves cleanup to the eval boundary");
            assert!(matches!(error, VmError::InvalidOperand));
            assert_caller_only(interp, stack);

            let _caller = stack.pop().expect("caller retained");
        });
    }

    fn assert_caller_only(_interp: &Interpreter, stack: &ActivationStack) {
        assert_eq!(stack.len(), 1);
        let caller = stack.last().expect("caller retained");
        assert_eq!(caller.function_id, 777);
        assert_eq!(caller.pc, 19);
        assert_eq!(caller.registers.get(0).unwrap(), Value::number_i32(7));
    }
}
