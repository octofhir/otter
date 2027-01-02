//! Eval execution and canonical native Function construction.
//!
//! Eval dispatch and the resolved native Function constructor recurse through
//! the VM compiler/runtime path while retaining their caller's roots.
//!
//! # Contents
//! - Indirect eval and host Script execution on the active stack.
//! - [`crate::SourceCompiler`] receives coerced text and live caller facts.
//! - `Function` argument coercion and linked code reuse in the active realm.
//!
//! # Invariants
//! - The compiler hook receives one goal and borrows direct caller facts.
//! - Direct eval returns a value. The caller owns register publication and PC.
//! - Function construction completes through the ordinary native call owner.
//! - Compiled eval / `new Function` modules link into the
//!   interpreter's code space, so escaping closures and classes keep
//!   resolvable global function ids.
//! - Each retained dynamic body carries its own immutable admitted source;
//!   reused source URLs never replace earlier live source text.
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
//! - Every other compiled `<main>` (indirect eval, host scripts, `Function`) runs as a SELF closure over no context.
//!
//! # See also
//! - [`crate::code_space`]
//! - [`crate::ExecutionContext`]

use crate::ValueWindow;
use crate::activation_stack::ActivationStack;
use crate::runtime_activation::CommittedValueError;
use otter_bytecode::DynamicFunctionKind;
use otter_bytecode::{EvalFlags, EvalGoal};
use smallvec::SmallVec;

use crate::{ExecutionContext, Interpreter, Value, VmError, abstract_ops, read_register};

impl Interpreter {
    /// §13.3.6.2 direct-eval identity probe (`SameValue(func, %eval%)`).
    #[inline]
    pub(crate) fn is_eval_intrinsic(&self, value: Value) -> bool {
        value.as_native_function().is_some_and(|native| {
            native.is_static_fn(&self.gc_heap, crate::intrinsics::number::global_eval)
        })
    }

    /// Keep the compile scope alive until the nested entry returns.
    fn link_eval(
        &mut self,
        source: String,
        goal: EvalGoal<'_>,
    ) -> Result<Option<(ExecutionContext, otter_resource::SourceCompileScope)>, VmError> {
        self.source_compiler()?
            .eval(source, goal, &self.resource_account)
            .map_err(|error| self.compile_error(error))?
            .map(|compiled| self.link_source(compiled))
            .transpose()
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
        function: &crate::CodeBlock,
    ) -> Result<Value, VmError> {
        let value = read_register(active.frame(), src_reg)?;
        let Some(text) = value.as_string(&self.gc_heap) else {
            return Ok(value);
        };
        let source = text.to_key_spelling(&self.gc_heap);
        let caller_context = read_register(active.frame(), ctx_reg)?;
        let mut caller_chain = self.eval_caller_chain(context, caller_context)?;
        let imports = function.imports.as_ref();
        caller_chain.imports = imports.map(|table| table.bindings.clone());
        self.run_direct_eval(
            source,
            EvalGoal::Direct {
                caller: &caller_chain,
                strict: function.is_strict,
                flags: EvalFlags::from_bits(flags),
            },
            imports,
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
        imports: Option<&std::sync::Arc<crate::module_records::SourceImports>>,
        ctx_reg: u16,
        active: &mut crate::activation_stack::DispatchFrame<'_>,
    ) -> Result<Value, VmError> {
        let Some((context, _scope)) = self.link_eval(source, goal)? else {
            return Ok(Value::undefined());
        };
        context.executable_module().inherit_imports(imports)?;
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
        self.run_eval(stack, source, EvalGoal::Script)
    }

    /// Execute `eval(source)` per §19.4.1.1 indirect-eval semantics:
    /// parse + compile via the embedder hook, then run `<main>` above an
    /// activation floor on the current rooted runtime turn. Caller-owned frames
    /// remain in place and are released only down to that floor.
    ///
    /// # Errors
    /// - [`VmError::SyntaxError`] when no source compiler is installed or
    ///   parsing / compilation fail.
    pub(crate) fn run_eval(
        &mut self,
        stack: &mut ActivationStack,
        value: &Value,
        goal: EvalGoal<'_>,
    ) -> Result<Value, VmError> {
        let Some(s) = value.as_string(&self.gc_heap) else {
            // Per §19.4.1.1 step 4, eval'd non-strings are returned
            // unchanged — `eval(42) === 42`.
            return Ok(*value);
        };
        let source = s.to_key_spelling(&self.gc_heap);
        let Some((context, _scope)) = self.link_eval(source, goal)? else {
            return Ok(Value::undefined());
        };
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
    pub(crate) fn run_function_expression(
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

    /// §20.2.1.1.1 CreateDynamicFunction steps 7–20: synthesise the
    /// `kind`-prefixed source text, compile through the source compiler, and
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

    /// Only the linked identity is realm-local. Syntax belongs to the host compiler.
    fn link_dynamic_function(
        &mut self,
        source: crate::dynamic_function_cache::DynamicFunctionSource,
    ) -> Result<ExecutionContext, VmError> {
        let (compiled, reusable) = self
            .source_compiler()?
            .function(
                source.kind,
                &source.params,
                &source.body,
                &self.resource_account,
            )
            .map_err(|e| self.compile_error(e))?;
        let (context, _scope) = self.link_source(compiled)?;
        if reusable {
            self.dynamic_functions
                .insert(source, context.function_base());
        }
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
            return Ok(s.to_key_spelling(&self.gc_heap));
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
            module_inits: None,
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
        interp.set_source_compiler(Some(std::sync::Arc::new(
            crate::source_compile::FixtureCompiler(eval_module),
        )));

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
                        None,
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
                    None,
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
                    None,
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
