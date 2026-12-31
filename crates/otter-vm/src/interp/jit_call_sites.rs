//! Prepare direct calls and candidate bodies from one sweep of a snapshot.
//!
//! # Contents
//! - [Baker::bake_call_site_plans] visits ordinary targets immediately.
//! - [PendingMethods] keeps only logical PCs until ordinary calls are done.
//! - [method_targets] moves one observed chain into guard order.
//!
//! # Invariants
//! - Charge ordinary sites before methods, then fill gaps for a constructor's
//!   known receiver. Within each group retain source order, even when one
//!   instruction owns both a method and an ordinary call slot.
//! - A logical PC selects live counters. The byte PC identifies the plan.
//!   Only the selected target's frequency travels with its owned body.
//! - No feedback directory guard survives a recursive bake. Sorting moves
//!   owned observations of one site and preserves equal-count order.
//!
//! # See also
//! - [super::inline_snapshot_budget] bounds preparation across nested bodies.
//! - [super::receiver_methods] proves inherited targets for fresh receivers.

#![forbid(unsafe_code)]

use super::*;
use otter_bytecode::wordcode::SiteKind;

#[derive(Default)]
struct PendingMethods {
    pcs: SmallVec<[u32; 8]>,
}

impl PendingMethods {
    /// Enqueue the property side, then indicate whether to read the call side.
    fn visit(&mut self, pc: u32, op: Op, optimizing: bool) -> bool {
        match SiteKind::of(op) {
            SiteKind::Call => true,
            SiteKind::Method => {
                self.pcs.push(pc);
                true
            }
            SiteKind::Load | SiteKind::Store
                if optimizing
                    && matches!(
                        op,
                        Op::LoadProperty | Op::StoreProperty | Op::StorePropertyStrict
                    ) =>
            {
                self.pcs.push(pc);
                false
            }
            _ => false,
        }
    }
}

/// The most frequent receiver gets the first guard. Native leaves use
/// their declared entry in a separate pass and have no candidate body.
fn method_targets(
    state: MethodCallFeedback,
) -> Option<SmallVec<[PolyMethodTarget; MAX_POLY_METHOD_TARGETS]>> {
    match state {
        MethodCallFeedback::Mono {
            method_fid,
            recv_shape,
            prototype,
            method_field,
        } => Some(smallvec::smallvec![PolyMethodTarget {
            method_fid,
            recv_shape,
            prototype,
            method_field,
            hits: crate::HitCount::new(1),
        }]),
        MethodCallFeedback::Poly(observed) => {
            let mut targets = *observed;
            targets.sort_by_key(|t| std::cmp::Reverse(t.hits.get()));
            Some(targets)
        }
        MethodCallFeedback::MonoNativeLeaf { .. } | MethodCallFeedback::Megamorphic => None,
    }
}

impl Baker<'_> {
    /// Call-site plan baking shared by an outermost body and a spliced one.
    ///
    /// Every body owns its nested candidate tables. One depth/work
    /// budget bounds the whole tree independently of generated-entry tiering.
    pub(super) fn bake_call_site_plans(
        &mut self,
        view: &mut jit::JitCompileSnapshot,
        context: &ExecutionContext,
        receiver: Option<ConstructReceiver>,
        tier: jit_debug::JitDebugTier,
        budget: &mut InlineSnapshotBudget,
    ) {
        let fid = view.code_block.id;
        let mut methods = PendingMethods::default();
        let optimizing = tier == jit_debug::JitDebugTier::Optimizing;
        for index in 0..view.instructions.len() {
            let instr = &view.instructions[index];
            let instruction = instr.resolve(&view.code_block);
            let instruction_pc = instruction.instruction_pc;
            let op = view.code_block.op(instruction);
            if !methods.visit(instruction_pc, op, optimizing) {
                continue;
            }
            let Some(state) = view
                .code_block
                .call_distribution_at(instruction_pc as usize)
            else {
                continue;
            };
            let call_byte_pc = instr.byte_pc;
            let is_construct = matches!(
                op,
                Op::New | Op::NewSpread | Op::SuperConstruct | Op::SuperConstructSpread
            );
            let unresolved_call_kind = match op {
                Op::New | Op::NewSpread => jit::JitDirectCallKind::Construct,
                Op::SuperConstruct | Op::SuperConstructSpread => {
                    jit::JitDirectCallKind::SuperConstruct
                }
                _ => jit::JitDirectCallKind::Plain,
            };
            let targets: &[_] = match &state {
                feedback::CallSiteDistribution::Mono(target) => std::slice::from_ref(target),
                // `f.call(...)` applying several functions: the site keeps
                // the intrinsic's proof and calls whichever function it gets.
                feedback::CallSiteDistribution::Poly(targets)
                    if targets.iter().all(|target| {
                        matches!(
                            target.target,
                            feedback::OrdinaryCallTarget::FunctionPrototypeCall(_)
                                | feedback::OrdinaryCallTarget::FunctionPrototypeCallNative(_)
                        )
                    }) =>
                {
                    if let Some(proof) =
                        self.function_prototype_call_proof(view, context, op, instruction_pc)
                    {
                        view.function_prototype_calls.insert(
                            call_byte_pc,
                            jit::JitFunctionPrototypeCallSite {
                                proof,
                                callee: None,
                                native: None,
                            },
                        );
                    }
                    continue;
                }
                feedback::CallSiteDistribution::Poly(targets) if op == Op::CallForwardArguments => {
                    self.record_jit_inline_candidate(
                        &view.code_block,
                        instruction_pc,
                        tier,
                        None,
                        Some(jit_debug::JitInlineRejectionReason::Polymorphic),
                    );
                    targets.as_slice()
                }
                state => {
                    let reason = match state {
                        feedback::CallSiteDistribution::Poly(_) => {
                            jit_debug::JitInlineRejectionReason::Polymorphic
                        }
                        feedback::CallSiteDistribution::Megamorphic => {
                            jit_debug::JitInlineRejectionReason::Megamorphic
                        }
                        feedback::CallSiteDistribution::Mono(_) => unreachable!(),
                    };
                    self.record_jit_inline_candidate(
                        &view.code_block,
                        instruction_pc,
                        tier,
                        None,
                        Some(reason),
                    );
                    continue;
                }
            };
            let target_count = targets.len() as u32;
            for (target_index, target) in targets.iter().enumerate() {
                let target_index = target_index as u32;
                let function_prototype_call = matches!(
                    target.target,
                    feedback::OrdinaryCallTarget::FunctionPrototypeCall(_)
                );
                let callee_fid = match target.target {
                    // `native.call(...)`: the site keeps the intrinsic's proof
                    // and calls the native it is applied to.
                    feedback::OrdinaryCallTarget::FunctionPrototypeCallNative(stub_id) => {
                        let native = crate::jit_static_native::jit_leaf_builtin(stub_id)
                            .zip(crate::jit_static_native::jit_static_call_ref_in(
                                stub_id,
                                &self.env.heap,
                            ))
                            .map(
                                |(declaration, builtin_native_ref)| jit::JitStaticNativeCall {
                                    builtin_native_ref,
                                    leaf_stub_id: stub_id,
                                    argument_count: declaration.argument_count,
                                },
                            );
                        if let Some(proof) =
                            self.function_prototype_call_proof(view, context, op, instruction_pc)
                        {
                            view.function_prototype_calls
                                .entry(call_byte_pc)
                                .and_modify(|site| {
                                    site.callee = None;
                                    site.native = None;
                                })
                                .or_insert(jit::JitFunctionPrototypeCallSite {
                                    proof,
                                    callee: None,
                                    native,
                                });
                        }
                        continue;
                    }
                    feedback::OrdinaryCallTarget::Native => {
                        view.native_calls
                            .insert(call_byte_pc, jit::JitNativeCall::Native);
                        continue;
                    }
                    feedback::OrdinaryCallTarget::Intrinsic(kind) => {
                        // A method intrinsic specializes `receiver.method(...)`,
                        // whether the method was loaded by the call itself or
                        // before it with the receiver kept beside it; the
                        // others, a plain call or construction.
                        let form_site = if kind.is_method() {
                            matches!(op, Op::CallMethodValue | Op::CallWithThis)
                        } else if kind == jit::IntrinsicCallKind::ReflectApply {
                            // `Reflect.apply(...)` ignores the namespace it
                            // was read from.
                            matches!(op, Op::Call | Op::CallMethodValue | Op::CallWithThis)
                        } else {
                            matches!(op, Op::Call | Op::New)
                        };
                        let native = if form_site
                            && self.env.foreign_function_realm(fid).is_none()
                            && let Some(callable) = self.env.callable(kind)
                        {
                            let identity_cell =
                                self.bake_held_identity_cell(Value::native_function(callable));
                            jit::JitNativeCall::Intrinsic(jit::JitIntrinsicCallProof {
                                kind,
                                identity_cell,
                                realm_id: self.env.function_realm_id(fid),
                            })
                        } else {
                            jit::JitNativeCall::Native
                        };
                        view.native_calls.insert(call_byte_pc, native);
                        continue;
                    }
                    feedback::OrdinaryCallTarget::Bytecode(callee_fid)
                    | feedback::OrdinaryCallTarget::FunctionPrototypeCall(callee_fid) => callee_fid,
                    feedback::OrdinaryCallTarget::StaticNative(stub_id) => {
                        let name = crate::native_abi::runtime_stub_name(stub_id);
                        let declaration = crate::jit_static_native::jit_leaf_builtin(stub_id)
                            .expect("native leaf call feedback names a declared entry");
                        // Feedback recorded a call to this builtin, so the isolate
                        // installed it and its external-ref index exists; a
                        // compiler thread still misses it while the mutator
                        // interns another reference, and the site then calls
                        // through the generic native path.
                        let Some(builtin_native_ref) =
                            crate::jit_static_native::jit_static_call_ref_in(
                                stub_id,
                                &self.env.heap,
                            )
                        else {
                            view.native_calls
                                .insert(call_byte_pc, jit::JitNativeCall::Native);
                            continue;
                        };
                        view.native_calls.insert(
                            call_byte_pc,
                            jit::JitNativeCall::Leaf(jit::JitStaticNativeCall {
                                builtin_native_ref,
                                leaf_stub_id: stub_id,
                                argument_count: declaration.argument_count,
                            }),
                        );
                        self.record_jit_inline_candidate(
                            &view.code_block,
                            instruction_pc,
                            tier,
                            None,
                            Some(jit_debug::JitInlineRejectionReason::StaticNative {
                                target: name,
                            }),
                        );
                        self.record_jit_static_native_call_plan(fid, instruction_pc, tier, name);
                        continue;
                    }
                };
                let Ok(callee_context) = context.for_function(callee_fid) else {
                    self.record_jit_inline_candidate(
                        &view.code_block,
                        instruction_pc,
                        tier,
                        Some(callee_fid),
                        Some(jit_debug::JitInlineRejectionReason::MissingCallee),
                    );
                    self.record_jit_direct_call_plan(
                        unresolved_call_kind,
                        fid,
                        instruction_pc,
                        tier,
                        callee_fid,
                        target_index,
                        target_count,
                        jit_debug::JitDirectCallPlanOutcome::Rejected {
                            reason: jit_debug::JitDirectCallRejectionReason::MissingCallee,
                        },
                    );
                    continue;
                };
                if self.unlinked_body(&callee_context, callee_fid) {
                    self.record_jit_inline_candidate(
                        &view.code_block,
                        instruction_pc,
                        tier,
                        Some(callee_fid),
                        Some(jit_debug::JitInlineRejectionReason::UnlinkedBody),
                    );
                    continue;
                }
                let Some(callee) = callee_context.compiled_function(callee_fid) else {
                    self.record_jit_inline_candidate(
                        &view.code_block,
                        instruction_pc,
                        tier,
                        Some(callee_fid),
                        Some(jit_debug::JitInlineRejectionReason::MissingCallee),
                    );
                    self.record_jit_direct_call_plan(
                        unresolved_call_kind,
                        fid,
                        instruction_pc,
                        tier,
                        callee_fid,
                        target_index,
                        target_count,
                        jit_debug::JitDirectCallPlanOutcome::Rejected {
                            reason: jit_debug::JitDirectCallRejectionReason::MissingCallee,
                        },
                    );
                    continue;
                };
                let direct_ineligible = !callee.admits_generated_call(unresolved_call_kind);
                // A body that materializes `arguments`, or takes a rest list,
                // reads the actual-argument window its generated caller
                // publishes, so it keeps direct linkage; elided `arguments`
                // reads and forwarding are served from the call's values.
                let inline_ineligible =
                    direct_ineligible || !callee.splices_without_argument_frame();
                if inline_ineligible {
                    self.record_jit_inline_candidate(
                        &view.code_block,
                        instruction_pc,
                        tier,
                        Some(callee_fid),
                        Some(jit_debug::JitInlineRejectionReason::Ineligible {
                            generator: callee.is_generator,
                            async_function: callee.is_async,
                            async_generator: callee.is_async_generator,
                            needs_arguments: callee.needs_arguments,
                            has_rest: callee.has_rest,
                            contains_direct_eval: callee.contains_direct_eval,
                            derived_constructor: callee.is_derived_constructor,
                            makes_function: callee.makes_function,
                        }),
                    );
                }
                if direct_ineligible {
                    self.record_jit_direct_call_plan(
                        unresolved_call_kind,
                        fid,
                        instruction_pc,
                        tier,
                        callee_fid,
                        target_index,
                        target_count,
                        jit_debug::JitDirectCallPlanOutcome::Rejected {
                            reason: jit_debug::JitDirectCallRejectionReason::IneligibleFunction,
                        },
                    );
                    continue;
                }
                let mut construct_receiver = None;
                let direct_call_outcome = if let Some(mut plan) =
                    self.env.current_direct_callee_plan(callee)
                {
                    debug_assert_eq!(plan.function_id, callee_fid);
                    plan.callee_cell = self.bake_callee_identity_cell();
                    let receiver_allocation = if is_construct && !callee.is_derived_constructor {
                        view.code_block
                            .construct_family_at(instruction_pc as usize)
                            .and_then(|family| {
                                self.bake_receiver_allocation_plan(callee_fid, family)
                            })
                            .map(|(allocation, receiver)| {
                                construct_receiver = Some(receiver);
                                allocation
                            })
                    } else {
                        None
                    };
                    let callee = jit::JitDirectCallee {
                        plan,
                        receiver_allocation,
                    };
                    if is_construct {
                        view.direct_constructs.insert(call_byte_pc, callee);
                    } else if function_prototype_call {
                        if let Some(proof) =
                            self.function_prototype_call_proof(view, context, op, instruction_pc)
                        {
                            // A second applied function leaves the site with
                            // the proof alone.
                            view.function_prototype_calls
                                .entry(call_byte_pc)
                                .and_modify(|site| {
                                    site.callee = None;
                                    site.native = None;
                                })
                                .or_insert(jit::JitFunctionPrototypeCallSite {
                                    proof,
                                    callee: Some(callee),
                                    native: None,
                                });
                        }
                    } else {
                        view.direct_callees
                            .entry(call_byte_pc)
                            .or_default()
                            .push(callee);
                    }
                    jit_debug::JitDirectCallPlanOutcome::Available {
                        code_object_id: plan.code_object_id,
                        target_tier: match plan.tier {
                            native_abi::NativeFrameKind::Baseline => {
                                jit_debug::JitDebugTier::Template
                            }
                            native_abi::NativeFrameKind::Optimizing => {
                                jit_debug::JitDebugTier::Optimizing
                            }
                            native_abi::NativeFrameKind::Interpreter
                            | native_abi::NativeFrameKind::Host => {
                                jit_debug::JitDebugTier::Interpreter
                            }
                        },
                        this_mode: if is_construct && callee.plan.is_derived_constructor {
                            jit::JitDirectCallThisMode::DerivedConstructor
                        } else if is_construct {
                            jit::JitDirectCallThisMode::ConstructReceiver
                        } else {
                            plan.this_mode
                        },
                    }
                } else {
                    jit_debug::JitDirectCallPlanOutcome::Rejected {
                        reason: jit_debug::JitDirectCallRejectionReason::NoEntryGeneration,
                    }
                };
                let call_kind = match (op, callee.is_derived_constructor) {
                    (Op::New | Op::NewSpread, false) => jit::JitDirectCallKind::Construct,
                    (Op::New | Op::NewSpread, true) => jit::JitDirectCallKind::DerivedConstruct,
                    (Op::SuperConstruct | Op::SuperConstructSpread, false) => {
                        jit::JitDirectCallKind::SuperConstruct
                    }
                    (Op::SuperConstruct | Op::SuperConstructSpread, true) => {
                        jit::JitDirectCallKind::DerivedSuperConstruct
                    }
                    _ => jit::JitDirectCallKind::Plain,
                };
                self.record_jit_direct_call_plan(
                    call_kind,
                    fid,
                    instruction_pc,
                    tier,
                    callee_fid,
                    target_index,
                    target_count,
                    direct_call_outcome,
                );
                if (is_construct
                    && (tier != jit_debug::JitDebugTier::Optimizing
                        || op != Op::New
                        || callee.is_derived_constructor
                        || callee.is_arrow))
                    || op == Op::CallSpread
                {
                    continue;
                }
                // Only the optimizing tier splices a reduced `f.call` target.
                let tier_splices =
                    !function_prototype_call || tier == jit_debug::JitDebugTier::Optimizing;
                if (tier == jit_debug::JitDebugTier::Optimizing
                    && !view.code_block.admits_graph_splice_at(instruction_pc))
                    || inline_ineligible
                    || target_count != 1
                    || !tier_splices
                    || !callee.admits_graph_inlining()
                {
                    continue;
                }
                let prepared = self.bake_inline_body(
                    &callee_context,
                    callee_fid,
                    tier,
                    budget,
                    Some(InlineSite::plain(call_byte_pc)),
                    view.code_block.call_frequency_at(instruction_pc as usize),
                    construct_receiver,
                );
                let body = match prepared {
                    Ok(body) => body,
                    Err(reason) => {
                        self.record_jit_inline_candidate(
                            &view.code_block,
                            instruction_pc,
                            tier,
                            Some(callee_fid),
                            Some(reason),
                        );
                        continue;
                    }
                };
                self.record_jit_inline_candidate(
                    &view.code_block,
                    instruction_pc,
                    tier,
                    Some(callee_fid),
                    None,
                );
                view.inline_callees
                    .insert(call_byte_pc, jit::JitInlineCallee { body });
            }
        }

        self.bake_pending_methods(view, context, tier, budget, &methods.pcs);
        if let Some(receiver) = receiver {
            self.bake_receiver_methods(view, context, receiver, tier, budget, &methods.pcs);
        }
    }

    /// Inherited accessor slots link getters/setters without offering a body.
    fn bake_pending_methods(
        &mut self,
        view: &mut jit::JitCompileSnapshot,
        context: &ExecutionContext,
        tier: jit_debug::JitDebugTier,
        budget: &mut InlineSnapshotBudget,
        pcs: &[u32],
    ) {
        let fid = view.code_block.id;
        for &instruction_pc in pcs {
            let instruction = &view.instructions[instruction_pc as usize];
            let call_byte_pc = instruction.byte_pc;
            let accessor_byte = match instruction.op(&view.code_block) {
                Op::CallMethodValue => None,
                Op::LoadProperty => Some(crate::object::ACCESSOR_CELL_GETTER_BYTE),
                Op::StoreProperty | Op::StorePropertyStrict => {
                    Some(crate::object::ACCESSOR_CELL_SETTER_BYTE)
                }
                _ => unreachable!("queued a non-method property operation"),
            };
            let Some(targets) = instruction
                .property_ic_site(&view.code_block)
                .and_then(|site| self.env.method_target_feedback(site))
                .and_then(method_targets)
            else {
                continue;
            };
            let allow_body = tier != jit_debug::JitDebugTier::Optimizing
                || view.code_block.admits_graph_splice_at(instruction_pc);
            let mut method_targets = Vec::with_capacity(targets.len());
            let target_count = u32::try_from(targets.len()).unwrap_or(u32::MAX);
            let frequencies = inline_snapshot_budget::method_frequencies(
                &targets,
                view.code_block.call_frequency_at(instruction_pc as usize),
            );
            for (target_index, (target, frequency)) in targets.iter().zip(frequencies).enumerate() {
                let (callee_function_id, outcome) = match self.bake_one_method_target(
                    context,
                    target,
                    u32::try_from(target_index).unwrap_or(u32::MAX),
                    target_count,
                    tier,
                    budget,
                    Some(MethodSite {
                        caller: &view.code_block,
                        instruction_pc,
                        byte_pc: call_byte_pc,
                    }),
                    frequency,
                    accessor_byte,
                    allow_body,
                ) {
                    Ok(method) => {
                        let outcome = method.callee.map_or(
                            jit_debug::JitDirectCallPlanOutcome::Rejected {
                                reason: jit_debug::JitDirectCallRejectionReason::NoEntryGeneration,
                            },
                            |callee| {
                                let plan = callee.plan;
                                jit_debug::JitDirectCallPlanOutcome::Available {
                                    code_object_id: plan.code_object_id,
                                    target_tier: match plan.tier {
                                        native_abi::NativeFrameKind::Baseline => {
                                            jit_debug::JitDebugTier::Template
                                        }
                                        native_abi::NativeFrameKind::Optimizing => {
                                            jit_debug::JitDebugTier::Optimizing
                                        }
                                        native_abi::NativeFrameKind::Interpreter
                                        | native_abi::NativeFrameKind::Host => {
                                            jit_debug::JitDebugTier::Interpreter
                                        }
                                    },
                                    this_mode: jit::JitDirectCallThisMode::MethodReceiver,
                                }
                            },
                        );
                        method_targets.push(method);
                        (target.method_fid, outcome)
                    }
                    Err(reason) => (
                        target.method_fid,
                        jit_debug::JitDirectCallPlanOutcome::Rejected { reason },
                    ),
                };
                self.record_jit_direct_call_plan(
                    jit::JitDirectCallKind::Method,
                    fid,
                    instruction_pc,
                    tier,
                    callee_function_id,
                    u32::try_from(target_index).unwrap_or(u32::MAX),
                    target_count,
                    outcome,
                );
            }
            if !method_targets.is_empty() {
                view.method_targets.insert(call_byte_pc, method_targets);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_pass_separates_call_and_property_work_in_source_order() {
        for optimizing in [false, true] {
            let mut methods = PendingMethods::default();
            let ordinary: Vec<_> = [
                Op::LoadProperty,
                Op::LoadElement,
                Op::CallMethodValue,
                Op::StorePropertyStrict,
                Op::New,
                Op::CallForwardArguments,
                Op::StoreElement,
                Op::StoreProperty,
                Op::CallMethodValue,
                Op::TailCall,
            ]
            .into_iter()
            .enumerate()
            .filter_map(|(pc, op)| methods.visit(pc as u32, op, optimizing).then_some(pc))
            .collect();
            assert_eq!(ordinary, [2, 4, 5, 8, 9]);
            if optimizing {
                assert_eq!(methods.pcs.as_slice(), &[0, 2, 3, 7, 8]);
            } else {
                assert_eq!(methods.pcs.as_slice(), &[2, 8]);
            }
        }
    }
}
