//! Interpreter semantics and native activation regression fixtures.
//!
//! # Contents
//! Bytecode dispatch, call windows, runtime roots and native entry execution.
//!
//! # Invariants
//! Execution fixtures use the canonical activation contract and verified bytecode.
//!
//! # See also
//! - [`super::call_dispatch`] for the native continuation boundary.
#![allow(unused_imports)]
use crate::*;
use otter_bytecode::{
    Constant, Function, Instruction, Op, Operand, SourceKind as BcSourceKind, SpanEntry,
};

mod literal_roots;

fn spans_for(code: &[Instruction]) -> Vec<SpanEntry> {
    code.iter()
        .map(|i| SpanEntry {
            pc: i.pc,
            span: (0, 0),
        })
        .collect()
}

fn test_function(
    id: u32,
    name: &str,
    param_count: u16,
    scratch: u16,
    code: Vec<Instruction>,
) -> Function {
    // Mandatory verification rejects a reachable function end: cap every
    // fixture body with an explicit terminator when the test did not.
    let mut code = code;
    let needs_terminator = !matches!(
        code.last().map(|instruction| instruction.op),
        Some(Op::Return | Op::ReturnUndefined | Op::Throw)
    );
    if needs_terminator {
        let pc = code.last().map_or(0, |instruction| instruction.pc + 1);
        code.push(Instruction {
            pc,
            op: Op::ReturnUndefined,
            operands: vec![],
        });
    }
    let spans = spans_for(&code);
    Function {
        id,
        name: name.to_string(),
        span: (0, 0),
        locals: 0,
        scratch,
        param_count,
        length: param_count,
        scopes: Vec::new(),
        is_strict: false,
        is_arrow: false,
        is_method: false,
        has_rest: false,
        is_async: false,
        is_generator: false,
        is_async_generator: false,
        is_derived_constructor: false,
        is_module: false,
        needs_arguments: false,
        uses_arguments_callee: false,
        arguments_object_kind: ArgumentsObjectKind::Unmapped,
        mapped_argument_bindings: Vec::new(),
        source_text_range: None,
        source_text_span: None,
        module_url: String::new(),
        contains_direct_eval: false,
        primordial_iteration: false,
        ignores_this: false,
        asm_module: false,
        lazy: None,
        preparse: None,
        code: code.into(),
        spans: otter_bytecode::SpanTable::new(&spans),
        handlers: Vec::new(),
        number_hint_sites: Vec::new(),
        class_hint_sites: Vec::new(),
    }
}

fn module_with(code: Vec<Instruction>, scratch: u16) -> BytecodeModule {
    BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, scratch, code)],
        constants: vec![],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    }
}

fn with_test_runtime_turn<R>(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    body: impl FnOnce(&mut Interpreter, &mut ActivationStack) -> R,
) -> R {
    interp.with_runtime_turn(stack, |turn| {
        let (interp, stack) = turn.into_parts();
        body(interp, stack)
    })
}

fn complete_staged(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    staged: Result<(), crate::CommittedValueError>,
) -> Result<(), crate::CommittedValueError> {
    staged?;
    if stack.staged_request_mut().is_some() {
        crate::test_support::complete_staged_call(interp, stack, context)
            .map_err(crate::CommittedValueError::completed_call)
    } else {
        Ok(())
    }
}

#[test]
fn rooted_dispatch_rejects_a_different_activation_stack() {
    let module = module_with(Vec::new(), 1);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let mut other_interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut published = crate::test_support::FrameChainFixture::new();
    let mut unrelated = crate::test_support::FrameChainFixture::new();

    interp.with_runtime_turn(&mut published, |turn| {
        let (interp, published) = turn.into_parts();
        assert!(published.is_runtime_rooted_by(interp));
        assert!(!unrelated.is_runtime_rooted_by(interp));
        assert!(matches!(
            interp.dispatch_loop_above_rooted(&context, &mut unrelated, ActivationFloor::ROOT,),
            Err(VmError::InvalidOperand)
        ));
        assert!(matches!(
            other_interp.dispatch_loop_above_rooted(&context, published, ActivationFloor::ROOT,),
            Err(VmError::InvalidOperand)
        ));
    });

    assert!(!published.is_runtime_rooted_by(&interp));
}

fn jit_instr(
    op: Op,
    instruction_pc: u32,
    byte_pc: u32,
    operands: Vec<Operand>,
) -> jit::JitTestInstruction {
    jit::JitTestInstruction::new(op, instruction_pc, byte_pc, operands)
}

#[test]
fn osr_bail_policy_only_disables_target_loop_misses() {
    let instructions = vec![
        jit_instr(
            Op::LoadInt32,
            0,
            0,
            vec![Operand::Register(0), Operand::Imm32(0)],
        ),
        jit_instr(Op::Nop, 1, 20, vec![]),
        jit_instr(Op::Jump, 2, 40, vec![Operand::Imm32(-3)]),
    ];

    let snapshot = jit::JitCompileSnapshot::without_feedback(0, 0, 4, instructions);
    assert!(Interpreter::osr_bail_inside_target_loop_instructions(
        &snapshot.code_block,
        0,
        1
    ));
    assert!(!Interpreter::osr_bail_inside_target_loop_instructions(
        &snapshot.code_block,
        0,
        3
    ));
}

#[test]
fn returns_undefined_for_load_then_return() {
    let module = module_with(
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadUndefined,
                operands: vec![Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
        1,
    );
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    assert_eq!(interp.run(&context).unwrap(), Value::undefined());
}

#[test]
fn strict_store_global_binding_rejects_non_writable_global_property() {
    let code = vec![
        Instruction {
            pc: 0,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(0), Operand::Imm32(12)],
        },
        Instruction {
            pc: 1,
            op: Op::StoreGlobalBinding,
            operands: vec![
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::Imm32(1),
            ],
        },
        Instruction {
            pc: 2,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 1, code)],
        constants: vec![Constant::String {
            utf16: "NaN".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");

    let err = interp
        .run(&context)
        .expect_err("strict assignment to NaN should throw");
    assert!(matches!(err.error, VmError::Uncaught));
    assert!(err.message().contains("TypeError"));
}

#[test]
fn load_string_constant_reuses_traced_cache_entry() {
    let code = vec![
        Instruction {
            pc: 0,
            op: Op::LoadString,
            operands: vec![Operand::Register(0), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 1,
            op: Op::LoadString,
            operands: vec![Operand::Register(1), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 2,
            op: Op::Return,
            operands: vec![Operand::Register(1)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, code)],
        constants: vec![Constant::String {
            utf16: "cached literal".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");

    assert!(interp.run(&context).unwrap().is_string());
    assert_eq!(interp.literal_cell_count_for_test(), 1);

    interp.force_gc().expect("force GC");

    assert!(interp.run(&context).unwrap().is_string());
    assert_eq!(interp.literal_cell_count_for_test(), 1);
}

#[test]
fn load_literal_cells_distinguish_standalone_contexts() {
    fn module_with_string(name: &str, literal: &str) -> BytecodeModule {
        BytecodeModule {
            module: name.to_string(),
            template_sites: Vec::new(),
            source_kind: BcSourceKind::TypeScript,
            functions: vec![test_function(
                0,
                "<main>",
                0,
                1,
                vec![
                    Instruction {
                        pc: 0,
                        op: Op::LoadString,
                        operands: vec![Operand::Register(0), Operand::ConstIndex(0)],
                    },
                    Instruction {
                        pc: 1,
                        op: Op::Return,
                        operands: vec![Operand::Register(0)],
                    },
                ],
            )],
            constants: vec![Constant::String {
                utf16: literal.encode_utf16().collect(),
            }],
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        }
    }

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let first = interp
        .link_module(
            module_with_string("first.ts", "first literal"),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let second = interp
        .link_module(
            module_with_string("second.ts", "second literal"),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");

    assert!(interp.run(&first).unwrap().is_string());
    assert!(interp.run(&second).unwrap().is_string());
    assert_eq!(interp.literal_cell_count_for_test(), 2);
}

#[test]
fn literal_cell_stays_address_stable_across_growth_and_gc() {
    fn module_with_literal(index: usize) -> BytecodeModule {
        BytecodeModule {
            module: format!("literal-{index}.js"),
            template_sites: Vec::new(),
            source_kind: BcSourceKind::JavaScript,
            functions: vec![test_function(
                0,
                "<main>",
                0,
                1,
                vec![
                    Instruction {
                        pc: 0,
                        op: Op::LoadString,
                        operands: vec![Operand::Register(0), Operand::ConstIndex(0)],
                    },
                    Instruction {
                        pc: 1,
                        op: Op::Return,
                        operands: vec![Operand::Register(0)],
                    },
                ],
            )],
            constants: vec![Constant::String {
                utf16: format!("stable literal {index}").encode_utf16().collect(),
            }],
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        }
    }

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let anchor = interp
        .link_module(
            module_with_literal(0),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    assert!(interp.run(&anchor).expect("materialize anchor").is_string());
    let before = interp
        .literal_cell_addr_for_test(&anchor, 0)
        .expect("anchor cell");

    for index in 1..257 {
        let context = interp
            .link_module(
                module_with_literal(index),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture");
        assert!(interp.run(&context).expect("materialize churn").is_string());
    }
    assert_eq!(interp.literal_cell_count_for_test(), 257);
    assert_eq!(
        interp.literal_cell_addr_for_test(&anchor, 0),
        Some(before),
        "hash-table growth must not move the traced cell allocation"
    );

    interp.force_gc().expect("full moving collection");
    assert_eq!(
        interp.literal_cell_addr_for_test(&anchor, 0),
        Some(before),
        "collection rewrites the cell value without moving the cell"
    );
    assert!(interp.run(&anchor).expect("reload anchor").is_string());
}

#[test]
fn load_bigint_constant_reuses_traced_cache_entry() {
    let code = vec![
        Instruction {
            pc: 0,
            op: Op::LoadBigInt,
            operands: vec![Operand::Register(0), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 1,
            op: Op::LoadBigInt,
            operands: vec![Operand::Register(1), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 2,
            op: Op::Return,
            operands: vec![Operand::Register(1)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, code)],
        constants: vec![Constant::BigInt {
            decimal: "9007199254740993".to_string(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");

    let literals = interp.literal_cell_count_for_test();
    assert!(interp.run(&context).unwrap().is_big_int());
    assert_eq!(interp.literal_cell_count_for_test(), literals + 1);

    interp.force_gc().expect("force GC");

    assert!(interp.run(&context).unwrap().is_big_int());
    assert_eq!(interp.literal_cell_count_for_test(), literals + 1);
}

#[test]
fn load_bigint_literal_cells_distinguish_standalone_contexts() {
    fn module_with_bigint(name: &str, decimal: &str) -> BytecodeModule {
        BytecodeModule {
            module: name.to_string(),
            template_sites: Vec::new(),
            source_kind: BcSourceKind::TypeScript,
            functions: vec![test_function(
                0,
                "<main>",
                0,
                1,
                vec![
                    Instruction {
                        pc: 0,
                        op: Op::LoadBigInt,
                        operands: vec![Operand::Register(0), Operand::ConstIndex(0)],
                    },
                    Instruction {
                        pc: 1,
                        op: Op::Return,
                        operands: vec![Operand::Register(0)],
                    },
                ],
            )],
            constants: vec![Constant::BigInt {
                decimal: decimal.to_string(),
            }],
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        }
    }

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let first = interp
        .link_module(
            module_with_bigint("first.ts", "1"),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let second = interp
        .link_module(
            module_with_bigint("second.ts", "2"),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");

    let literals = interp.literal_cell_count_for_test();
    assert!(interp.run(&first).unwrap().is_big_int());
    assert!(interp.run(&second).unwrap().is_big_int());
    assert_eq!(interp.literal_cell_count_for_test(), literals + 2);
}

#[test]
fn direct_bytecode_call_binds_arguments_from_register_window() {
    let callee = test_function(
        1,
        "callee",
        3,
        2,
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadInt32,
                operands: vec![Operand::Register(3), Operand::Imm32(100)],
            },
            Instruction {
                pc: 1,
                op: Op::Mul,
                operands: vec![
                    Operand::Register(3),
                    Operand::Register(0),
                    Operand::Register(3),
                ],
            },
            Instruction {
                pc: 2,
                op: Op::LoadInt32,
                operands: vec![Operand::Register(4), Operand::Imm32(10)],
            },
            Instruction {
                pc: 3,
                op: Op::Mul,
                operands: vec![
                    Operand::Register(4),
                    Operand::Register(1),
                    Operand::Register(4),
                ],
            },
            Instruction {
                pc: 4,
                op: Op::Add,
                operands: vec![
                    Operand::Register(3),
                    Operand::Register(3),
                    Operand::Register(4),
                ],
            },
            Instruction {
                pc: 5,
                op: Op::Add,
                operands: vec![
                    Operand::Register(3),
                    Operand::Register(3),
                    Operand::Register(2),
                ],
            },
            Instruction {
                pc: 6,
                op: Op::Return,
                operands: vec![Operand::Register(3)],
            },
        ],
    );
    let main_code = vec![
        Instruction {
            pc: 0,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(1), Operand::Imm32(1)],
        },
        Instruction {
            pc: 1,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(2), Operand::Imm32(2)],
        },
        Instruction {
            pc: 2,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(3), Operand::Imm32(3)],
        },
        Instruction {
            pc: 3,
            op: Op::MakeFunction,
            operands: vec![Operand::Register(4), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 4,
            op: Op::Call,
            operands: vec![
                Operand::Register(0),
                Operand::Register(4),
                Operand::ConstIndex(3),
                Operand::Register(3),
                Operand::Register(1),
                Operand::Register(2),
            ],
        },
        Instruction {
            pc: 5,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 5, main_code), callee],
        constants: vec![Constant::FunctionId { index: 1 }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    assert_eq!(
        interp.run(&context).unwrap(),
        Value::number(NumberValue::Smi(312))
    );
}

#[test]
fn direct_bytecode_call_window_populates_arguments_object() {
    let mut callee = test_function(
        1,
        "callee",
        0,
        1,
        vec![
            Instruction {
                pc: 0,
                op: Op::CollectArguments,
                operands: vec![Operand::Register(0), Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
    );
    callee.needs_arguments = true;
    let main_code = vec![
        Instruction {
            pc: 0,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(1), Operand::Imm32(21)],
        },
        Instruction {
            pc: 1,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(2), Operand::Imm32(34)],
        },
        Instruction {
            pc: 2,
            op: Op::MakeFunction,
            operands: vec![Operand::Register(3), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 3,
            op: Op::Call,
            operands: vec![
                Operand::Register(0),
                Operand::Register(3),
                Operand::ConstIndex(2),
                Operand::Register(2),
                Operand::Register(1),
            ],
        },
        Instruction {
            pc: 4,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 4, main_code), callee],
        constants: vec![Constant::FunctionId { index: 1 }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let Some(args) = (interp.run(&context).unwrap()).as_object() else {
        panic!("expected arguments object");
    };
    assert_eq!(
        object::get(args, interp.gc_heap(), "0"),
        Some(Value::number(NumberValue::Smi(34)))
    );
    assert_eq!(
        object::get(args, interp.gc_heap(), "1"),
        Some(Value::number(NumberValue::Smi(21)))
    );
    assert_eq!(
        object::get(args, interp.gc_heap(), "length"),
        Some(Value::number(NumberValue::Smi(2)))
    );
}

#[test]
fn direct_bytecode_call_window_populates_rest_arguments() {
    let mut callee = test_function(
        1,
        "callee",
        1,
        1,
        vec![
            Instruction {
                pc: 0,
                op: Op::CollectRest,
                operands: vec![Operand::Register(1)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(1)],
            },
        ],
    );
    callee.has_rest = true;
    let main_code = vec![
        Instruction {
            pc: 0,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(1), Operand::Imm32(5)],
        },
        Instruction {
            pc: 1,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(2), Operand::Imm32(8)],
        },
        Instruction {
            pc: 2,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(3), Operand::Imm32(13)],
        },
        Instruction {
            pc: 3,
            op: Op::MakeFunction,
            operands: vec![Operand::Register(4), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 4,
            op: Op::Call,
            operands: vec![
                Operand::Register(0),
                Operand::Register(4),
                Operand::ConstIndex(3),
                Operand::Register(1),
                Operand::Register(3),
                Operand::Register(2),
            ],
        },
        Instruction {
            pc: 5,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 5, main_code), callee],
        constants: vec![Constant::FunctionId { index: 1 }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let Some(rest) = (interp.run(&context).unwrap()).as_array() else {
        panic!("expected rest array");
    };
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    let elements = array::with_elements(rest, interp.gc_heap(), |elements| elements.to_vec());
    assert_eq!(
        elements,
        vec![
            Value::number(NumberValue::Smi(13)),
            Value::number(NumberValue::Smi(8))
        ]
    );
    assert!(
        after > before,
        "CollectRest should allocate the rest array in young space"
    );
}

#[test]
fn bytecode_store_property_function_bag_uses_young_allocation_with_frame_roots() {
    let callee = test_function(1, "callee", 0, 0, Vec::new());
    let main_code = vec![
        Instruction {
            pc: 0,
            op: Op::MakeFunction,
            operands: vec![Operand::Register(0), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 1,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(1), Operand::Imm32(42)],
        },
        Instruction {
            pc: 2,
            op: Op::StoreProperty,
            operands: vec![
                Operand::Register(0),
                Operand::ConstIndex(1),
                Operand::Register(1),
                Operand::Register(2),
            ],
        },
        Instruction {
            pc: 3,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 3, main_code), callee],
        constants: vec![
            Constant::FunctionId { index: 1 },
            Constant::String {
                utf16: "custom".encode_utf16().collect(),
            },
        ],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let completion = interp.run(&context).unwrap();
    assert!(crate::is_callable(&completion));
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "StoreProperty should allocate function user props in young space"
    );
    let owner = completion
        .as_closure(interp.gc_heap())
        .expect("MakeFunction result is a per-instance closure");
    let desc = interp
        .ordinary_function_own_property_descriptor(Some(&context), Some(owner), 1, "custom")
        .unwrap()
        .expect("custom property descriptor");
    assert_eq!(
        descriptor_value(&desc),
        Value::number(NumberValue::from_i32(42))
    );
}

#[test]
fn bytecode_function_prototype_preserves_the_shared_caller_frame() {
    let mut module = module_with(Vec::new(), 4);
    module
        .functions
        .push(test_function(1, "target", 0, 1, Vec::new()));
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::function(1)).unwrap();
    stack.push(frame);

    let target = Value::function(1);
    let prototype = with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        match interp
            .ordinary_get_value(
                stack,
                Some(&context),
                target,
                target,
                &VmPropertyKey::String("prototype"),
                0,
            )
            .expect("prototype")
        {
            VmGetOutcome::Value(value) => value,
            VmGetOutcome::InvokeGetter { .. } => panic!("function prototype is a data property"),
        }
    });
    assert_eq!(
        stack.len(),
        1,
        "nested property lookup preserves caller depth"
    );
    assert_eq!(
        stack[0].registers.get(0).unwrap(),
        target,
        "nested property lookup preserves the caller register window"
    );

    let Some(proto) = (prototype).as_object() else {
        panic!("function prototype should be an object");
    };
    assert_eq!(
        object::get(proto, interp.gc_heap(), "constructor"),
        Some(Value::function(1))
    );
}

#[test]
fn handle_scoped_function_prototype_keeps_sibling_handle_live_without_a_frame() {
    let mut module = module_with(Vec::new(), 4);
    module
        .functions
        .push(test_function(1, "target", 0, 1, Vec::new()));
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let mut stack = crate::test_support::FrameChainFixture::new();
    let target = Value::function(1);
    let arg = Value::string(JsString::from_str("rooted-arg", interp.gc_heap_mut()).unwrap());

    let prototype = with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        interp
            .with_handle_scope(
                |interp, scope| -> Result<Value, crate::CommittedValueError> {
                    let target = interp.scoped_value(scope, target);
                    let arg = interp.scoped_value(scope, arg);
                    let target_value = interp.escape_scoped(target);
                    let result = interp.ordinary_get_value(
                        stack,
                        Some(&context),
                        target_value,
                        target_value,
                        &VmPropertyKey::String("prototype"),
                        0,
                    )?;
                    assert!(
                        interp.escape_scoped(arg).is_string(),
                        "unrelated handle remains live across nested allocation"
                    );
                    match result {
                        VmGetOutcome::Value(value) => Ok(value),
                        VmGetOutcome::InvokeGetter { .. } => {
                            panic!("function prototype is a data property")
                        }
                    }
                },
            )
            .expect("prototype")
    });
    assert!(
        stack.is_empty(),
        "frame-free property lookup leaves the shared activation stack empty"
    );

    let Some(proto) = (prototype).as_object() else {
        panic!("function prototype should be an object");
    };
    assert_eq!(
        object::get(proto, interp.gc_heap(), "constructor"),
        Some(target)
    );
}

#[test]
fn bytecode_instanceof_function_prototype_uses_stack_roots() {
    let module = module_with(Vec::new(), 4);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let lhs = object::alloc_object_old_for_fixture(interp.gc_heap_mut()).expect("lhs");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(1, Value::object(lhs)).unwrap();
    frame.registers.set(2, Value::function(0)).unwrap();
    stack.push(frame);
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let result = interp
        .object_protocol_value(
            &mut stack,
            &context,
            crate::ObjectProtocolValueOp::Instanceof,
            Value::object(lhs),
            Value::function(0),
        )
        .expect("instanceof");
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "instanceof should lazily allocate function .prototype through stack roots"
    );
    assert_eq!(result, Value::boolean(false));
    let desc = interp
        .ordinary_function_own_property_descriptor(Some(&context), None, 0, "prototype")
        .unwrap()
        .expect("prototype descriptor");
    assert!(descriptor_value(&desc).is_object());
}

#[test]
fn new_function_links_eval_chunk_into_shared_code_space() {
    let compiled_main = vec![
        Instruction {
            pc: 0,
            op: Op::MakeFunction,
            operands: vec![Operand::Register(0), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 1,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        },
    ];
    let inner = test_function(1, "anonymous", 0, 1, Vec::new());
    let compiled = BytecodeModule {
        module: "eval.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 1, compiled_main), inner],
        constants: vec![Constant::FunctionId { index: 1 }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let outer = module_with(Vec::new(), 4);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(outer, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    interp.set_eval_hook(Some(std::sync::Arc::new(move |_, _| {
        Ok(crate::CompiledEvalSource::Fresh(compiled.clone()))
    })));
    let arg = Value::string(JsString::from_str("", interp.gc_heap_mut()).unwrap());
    let args = [arg];
    let mut stack = crate::test_support::FrameChainFixture::new();

    let result = with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        interp
            .build_dynamic_function(
                stack,
                &context,
                ValueWindow::from(args.as_slice()),
                crate::eval_ops::DynamicFunctionKind::Normal,
            )
            .expect("Function constructor")
    });

    let fid = result
        .as_function()
        .or_else(|| {
            result
                .as_closure(interp.gc_heap())
                .map(|c| c.cached_function_id)
        })
        .expect("function value");
    assert_eq!(
        fid, 2,
        "eval chunk ids rebase past the outer chunk's single function"
    );
    let owner = context
        .for_function(fid)
        .expect("foreign id resolves through the shared code space");
    let function = owner
        .function(fid)
        .expect("function exists in its owning chunk");
    assert_eq!(function.name, "anonymous");
}

#[test]
fn get_iterator_map_snapshot_uses_old_iterator_state_allocation_with_frame_roots() {
    let module = module_with(Vec::new(), 5);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let map = crate::collections::alloc_map(interp.gc_heap_mut()).unwrap();
    crate::collections::map_set(
        map,
        interp.gc_heap_mut(),
        Value::number(NumberValue::from_i32(1)),
        Value::number(NumberValue::from_i32(10)),
    )
    .unwrap();
    crate::collections::map_set(
        map,
        interp.gc_heap_mut(),
        Value::number(NumberValue::from_i32(2)),
        Value::number(NumberValue::from_i32(20)),
    )
    .unwrap();

    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::map(map)).unwrap();
    stack.push(frame);

    let before = interp.gc_heap_mut().stats().old_allocated_bytes;
    interp.run_get_iterator_regs(&mut stack, 0, 1, 0).unwrap();
    let after = interp.gc_heap_mut().stats().old_allocated_bytes;
    assert!(
        after > before,
        "GetIterator over Map should allocate its iterator state in non-moving old space"
    );

    interp
        .run_iterator_next_regs(&mut stack[0], 2, 3, 1)
        .unwrap();
    assert_eq!(stack[0].registers.get(3).unwrap(), Value::boolean(false));
    let Some(pair) = (stack[0].registers.get(2).unwrap()).as_array() else {
        panic!("Map iterator should yield entry arrays");
    };
    let values = crate::array::with_elements(pair, interp.gc_heap(), |elements| elements.to_vec());
    assert_eq!(
        values,
        vec![
            Value::number(NumberValue::from_i32(1)),
            Value::number(NumberValue::from_i32(10)),
        ]
    );
}

#[test]
fn get_iterator_user_resume_uses_old_iterator_state_allocation_with_frame_roots() {
    let module = module_with(Vec::new(), 4);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let iterator_obj = object::alloc_object_old_for_fixture(interp.gc_heap_mut()).unwrap();

    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.pc = 0;
    interp.frame_ensure_cold(&mut frame).pending_get_iterator =
        Some(PendingGetIterator { pc: 0, dst: 1 });
    frame.registers.set(1, Value::object(iterator_obj)).unwrap();
    stack.push(frame);
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let operands = vec![Operand::Register(1), Operand::Register(0)];

    let before = interp.gc_heap_mut().stats().old_allocated_bytes;
    interp
        .drive_get_iterator(&mut stack, &context, operands.as_slice())
        .unwrap();
    let after = interp.gc_heap_mut().stats().old_allocated_bytes;

    assert!(
        after > before,
        "GetIterator resume should allocate user iterator state in non-moving old space"
    );
    assert!(stack[0].registers.get(1).unwrap().is_iterator());
    assert!(
        interp
            .frame_cold(&stack[0])
            .is_none_or(|c| c.pending_get_iterator.is_none())
    );
    assert_eq!(stack[0].pc, 1);
}

#[test]
fn array_callback_map_uses_stack_rooted_result_allocation() {
    fn identity_mapper(_: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
        Ok(args.argument(0))
    }

    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 3, Vec::new())],
        constants: vec![Constant::String {
            utf16: "map".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let source = crate::array::from_elements_old_for_fixture(
        interp.gc_heap_mut(),
        [Value::number(NumberValue::from_i32(12))],
    )
    .unwrap();
    let mapper =
        native_value_static(interp.gc_heap_mut(), "identityMapper", 1, identity_mapper).unwrap();
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::array(source)).unwrap();
    frame.registers.set(1, mapper).unwrap();
    stack.push(frame);
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;

    with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        let staged = interp.do_call_method_value(
            stack,
            &context,
            &[
                Operand::Register(2),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(1),
                Operand::Register(1),
            ],
        );
        complete_staged(interp, stack, &context, staged)
    })
    .expect("array map");

    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "Array.prototype.map should allocate its result through stack roots"
    );
    let Some(result) = (stack[0].registers.get(2).unwrap()).as_array() else {
        panic!("map should return an array");
    };
    assert_eq!(
        crate::array::get(result, interp.gc_heap(), 0),
        Value::number(NumberValue::from_i32(12))
    );
}

#[test]
fn call_method_on_nullish_receiver_reports_type_error() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "foo".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::undefined()).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("nullish method call should reject before intrinsic fallback");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::TypeError)
    ));
    assert_eq!(
        interp.error_detail(),
        Some(run_control::ErrorDetail::Message(
            "Cannot read properties of undefined (reading 'foo')".into()
        ))
    );
}

#[test]
fn call_method_on_missing_primitive_method_reports_not_callable() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "missing".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::number_i32(1)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("missing primitive method should reject as non-callable");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_string_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "slice".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.with_handle_scope(|interp, scope| {
        let mut proto = interp
            .constructor_prototype_value("String")
            .expect("String.prototype")
            .as_object()
            .expect("String.prototype object");
        assert!(
            object::ordinary_set_data_property(
                &mut proto,
                interp.gc_heap_mut(),
                "slice",
                Value::number_i32(1)
            )
            .expect("fixture assignment allocation")
        );
        let recv = Value::string(JsString::from_str("abc", interp.gc_heap_mut()).unwrap());
        let recv = interp.scoped_value(scope, recv);
        let context = interp
            .link_module(
                module.clone(),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture");
        let mut stack: crate::test_support::FrameChainFixture =
            crate::test_support::FrameChainFixture::new();
        let mut frame = interp
            .test_frame_for_function(&module.functions[0])
            .unwrap();
        frame.registers.set(0, interp.escape_scoped(recv)).unwrap();
        stack.push(frame);

        let err = {
            let staged = interp.do_call_method_value(
                &mut stack,
                &context,
                &[
                    Operand::Register(1),
                    Operand::Register(0),
                    Operand::ConstIndex(0),
                    Operand::ConstIndex(0),
                ],
            );
            complete_staged(interp, &mut stack, &context, staged)
        }
        .expect_err("non-callable String.prototype.slice should shadow builtin");

        assert!(matches!(
            err,
            crate::CommittedValueError::JavaScript(VmError::NotCallable)
        ));
    })
}

#[test]
fn call_method_string_char_code_at_builtin_fast_path() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.with_runtime_roots(|interp| {
        let recv = Value::string(JsString::from_str("abc", interp.gc_heap_mut()).unwrap());

        let stack = call_char_code_at(interp, recv).unwrap_or_else(|error| {
            panic!(
                "charCodeAt should resolve: {error:?}, detail={:?}",
                interp.error_detail()
            )
        });

        assert_eq!(stack[0].registers.get(2).unwrap(), Value::number_i32(98));
    })
}

#[test]
fn call_method_string_char_code_at_callable_shadow_falls_back() {
    fn replacement(_: &mut NativeCtx<'_>, _: ValueWindow<'_>) -> Result<Value, NativeError> {
        Ok(Value::number_i32(777))
    }

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.with_handle_scope(|interp, scope| {
        let mut proto = interp
            .constructor_prototype_value("String")
            .expect("String.prototype")
            .as_object()
            .expect("String.prototype object");
        let proto_root = interp.scoped_value(scope, Value::object(proto));
        let replacement = native_value_static(interp.gc_heap_mut(), "replacement", 1, replacement)
            .expect("replacement");
        proto = interp
            .escape_scoped(proto_root)
            .as_object()
            .expect("String.prototype root");
        assert!(
            object::ordinary_set_data_property(
                &mut proto,
                interp.gc_heap_mut(),
                "charCodeAt",
                replacement
            )
            .expect("fixture assignment allocation")
        );
        let recv = Value::string(JsString::from_str("abc", interp.gc_heap_mut()).unwrap());

        let stack = call_char_code_at(interp, recv).expect("charCodeAt shadow should resolve");

        assert_eq!(stack[0].registers.get(2).unwrap(), Value::number_i32(777));
    })
}

#[test]
fn call_method_string_char_code_at_non_callable_shadows_builtin() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.with_runtime_roots(|interp| {
        let mut proto = interp
            .constructor_prototype_value("String")
            .expect("String.prototype")
            .as_object()
            .expect("String.prototype object");
        assert!(
            object::ordinary_set_data_property(
                &mut proto,
                interp.gc_heap_mut(),
                "charCodeAt",
                Value::number_i32(1)
            )
            .expect("fixture assignment allocation")
        );
        let recv = Value::string(JsString::from_str("abc", interp.gc_heap_mut()).unwrap());

        let err = call_char_code_at(interp, recv)
            .expect_err("non-callable String.prototype.charCodeAt should shadow builtin");

        assert!(matches!(
            err,
            crate::CommittedValueError::JavaScript(VmError::NotCallable)
        ));
    })
}

fn call_char_code_at(
    interp: &mut Interpreter,
    recv: Value,
) -> Result<crate::test_support::FrameChainFixture, crate::CommittedValueError> {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 3, Vec::new())],
        constants: vec![Constant::String {
            utf16: "charCodeAt".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    interp.with_handle_scope(|interp, scope| {
        let recv = interp.scoped_value(scope, recv);
        let context = interp
            .link_module(
                module.clone(),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture");
        assert!(
            interp
                .escape_scoped(recv)
                .as_string(interp.gc_heap())
                .is_some(),
            "rooted receiver survives module linking"
        );
        let mut stack: crate::test_support::FrameChainFixture =
            crate::test_support::FrameChainFixture::new();
        let mut frame = interp
            .test_frame_for_function(&module.functions[0])
            .unwrap();
        assert!(
            interp
                .escape_scoped(recv)
                .as_string(interp.gc_heap())
                .is_some(),
            "rooted receiver survives frame allocation"
        );
        frame.registers.set(0, interp.escape_scoped(recv)).unwrap();
        frame.registers.set(1, Value::number_i32(1)).unwrap();
        stack.push(frame);
        with_test_runtime_turn(interp, &mut stack, |interp, stack| {
            let staged = interp.do_call_method_value(
                stack,
                &context,
                &[
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::ConstIndex(0),
                    Operand::ConstIndex(1),
                    Operand::Register(1),
                ],
            );
            complete_staged(interp, stack, &context, staged)
        })?;
        Ok(stack)
    })
}

#[test]
fn call_method_number_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "toString".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Number")
        .expect("Number.prototype")
        .as_object()
        .expect("Number.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "toString",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::number_i32(7)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Number.prototype.toString should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_number_to_string_builtin_fast_path() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");

    let stack = call_number_to_string(&mut interp, Value::number_i32(42), None)
        .expect("Number.prototype.toString should resolve");

    let result = stack[0]
        .registers
        .get(2)
        .unwrap()
        .as_string(interp.gc_heap_mut())
        .expect("string result")
        .to_lossy_string(interp.gc_heap());
    assert_eq!(result, "42");
    assert!(!interp.number_strings.small[42].get().is_undefined());
}

#[test]
fn call_method_number_to_string_callable_shadow_falls_back() {
    fn replacement(_: &mut NativeCtx<'_>, _: ValueWindow<'_>) -> Result<Value, NativeError> {
        Ok(Value::number_i32(777))
    }

    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.with_handle_scope(|interp, scope| {
        let mut proto = interp
            .constructor_prototype_value("Number")
            .expect("Number.prototype")
            .as_object()
            .expect("Number.prototype object");
        let proto_root = interp.scoped_value(scope, Value::object(proto));
        let replacement = native_value_static(interp.gc_heap_mut(), "replacement", 1, replacement)
            .expect("replacement");
        proto = interp
            .escape_scoped(proto_root)
            .as_object()
            .expect("Number.prototype root");
        assert!(
            object::ordinary_set_data_property(
                &mut proto,
                interp.gc_heap_mut(),
                "toString",
                replacement
            )
            .expect("fixture assignment allocation")
        );

        let stack = call_number_to_string(interp, Value::number_i32(42), None)
            .expect("Number.prototype.toString shadow should resolve");

        assert_eq!(stack[0].registers.get(2).unwrap(), Value::number_i32(777));
    })
}

#[test]
fn call_method_number_to_string_non_decimal_radix_falls_back() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");

    let stack = call_number_to_string(
        &mut interp,
        Value::number_i32(42),
        Some(Value::number_i32(16)),
    )
    .expect("Number.prototype.toString radix should resolve");

    let result = stack[0]
        .registers
        .get(2)
        .unwrap()
        .as_string(interp.gc_heap_mut())
        .expect("string result")
        .to_lossy_string(interp.gc_heap());
    assert_eq!(result, "2a");
}

fn call_number_to_string(
    interp: &mut Interpreter,
    recv: Value,
    arg: Option<Value>,
) -> Result<crate::test_support::FrameChainFixture, crate::CommittedValueError> {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 4, Vec::new())],
        constants: vec![Constant::String {
            utf16: "toString".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, recv).unwrap();
    let has_arg = arg.is_some();
    if let Some(arg) = arg {
        frame.registers.set(1, arg).unwrap();
    }
    stack.push(frame);
    let operands = if !has_arg {
        vec![
            Operand::Register(2),
            Operand::Register(0),
            Operand::ConstIndex(0),
            Operand::ConstIndex(0),
        ]
    } else {
        vec![
            Operand::Register(2),
            Operand::Register(0),
            Operand::ConstIndex(0),
            Operand::ConstIndex(1),
            Operand::Register(1),
        ]
    };
    with_test_runtime_turn(interp, &mut stack, |interp, stack| {
        let staged = interp.do_call_method_value(stack, &context, &operands);
        complete_staged(interp, stack, &context, staged)
    })?;
    Ok(stack)
}

#[test]
fn call_method_boolean_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "valueOf".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Boolean")
        .expect("Boolean.prototype")
        .as_object()
        .expect("Boolean.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "valueOf",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::boolean(true)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Boolean.prototype.valueOf should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_bigint_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "toString".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("BigInt")
        .expect("BigInt.prototype")
        .as_object()
        .expect("BigInt.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "toString",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let bigint =
        crate::bigint::BigIntValue::from_i32(interp.gc_heap_mut(), 7).expect("bigint allocation");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::big_int(bigint)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable BigInt.prototype.toString should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_symbol_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "valueOf".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Symbol")
        .expect("Symbol.prototype")
        .as_object()
        .expect("Symbol.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "valueOf",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let symbol = JsSymbol::new(interp.gc_heap_mut(), None).expect("symbol allocation");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::symbol(symbol)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Symbol.prototype.valueOf should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_weak_ref_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "deref".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("WeakRef")
        .expect("WeakRef.prototype")
        .as_object()
        .expect("WeakRef.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "deref",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let target = Value::object(
        crate::object::alloc_object_old_for_fixture(interp.gc_heap_mut()).expect("target object"),
    );
    let weak_ref =
        crate::test_support::alloc_weak_ref(interp.gc_heap_mut(), &target).expect("weak ref");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::weak_ref(weak_ref)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable WeakRef.prototype.deref should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_finalization_registry_prototype_non_callable_shadows_builtin() {
    fn cleanup(_: &mut NativeCtx<'_>, _: ValueWindow<'_>) -> Result<Value, NativeError> {
        Ok(Value::undefined())
    }

    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "unregister".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("FinalizationRegistry")
        .expect("FinalizationRegistry.prototype")
        .as_object()
        .expect("FinalizationRegistry.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "unregister",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let cleanup =
        native_value_static(interp.gc_heap_mut(), "cleanup", 0, cleanup).expect("cleanup function");
    let registry = crate::test_support::alloc_finalization_registry(interp.gc_heap_mut(), cleanup)
        .expect("registry");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame
        .registers
        .set(0, Value::finalization_registry(registry))
        .unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable FinalizationRegistry.prototype.unregister should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_promise_expando_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "then".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let promise = promise_dispatch::pending_runtime_rooted(&mut interp).unwrap();
    let mut bag = property_dispatch::promise_ensure_expando_pub(interp.gc_heap_mut(), &promise)
        .expect("promise expando");
    assert!(
        object::define_own_property_in_place(
            &mut bag,
            interp.gc_heap_mut(),
            "then",
            crate::object::PropertyDescriptor::data(Value::number_i32(1), true, true, true)
        )
        .expect("fixture property allocation")
    );

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::promise(promise)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable own promise method should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_promise_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "then".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let promise = promise_dispatch::pending_runtime_rooted(&mut interp).unwrap();
    let mut proto = interp
        .constructor_prototype_value("Promise")
        .expect("Promise.prototype")
        .as_object()
        .expect("Promise.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "then",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::promise(promise)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Promise.prototype.then should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_array_own_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "map".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let non_callable = interp.with_handle_scope(|interp, scope| {
        let value = interp.scoped_value(scope, Value::number_i32(1));
        let array = interp
            .scoped_array_from(scope, &[value])
            .expect("array allocation");
        interp
            .scoped_set(scope, array, "map", value)
            .expect("array expando property");
        let context = interp
            .link_module(
                module.clone(),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture");
        let mut stack: crate::test_support::FrameChainFixture =
            crate::test_support::FrameChainFixture::new();
        let mut frame = interp
            .test_frame_for_function(&module.functions[0])
            .unwrap();
        frame.registers.set(0, interp.escape_scoped(array)).unwrap();
        stack.push(frame);
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        let err = complete_staged(interp, &mut stack, &context, staged)
            .expect_err("non-callable own array method should shadow builtin");
        matches!(
            err,
            crate::CommittedValueError::JavaScript(VmError::NotCallable)
        )
    });
    assert!(non_callable);
}

#[test]
fn call_method_regexp_own_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "exec".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let units: Vec<u16> = "x".encode_utf16().collect();
    let regexp = JsRegExp::compile(interp.gc_heap_mut(), &units, "").expect("regexp");
    let mut bag = property_dispatch::regexp_ensure_expando_pub(interp.gc_heap_mut(), &regexp)
        .expect("regexp expando");
    assert!(
        object::define_own_property_in_place(
            &mut bag,
            interp.gc_heap_mut(),
            "exec",
            crate::object::PropertyDescriptor::data(Value::number_i32(1), true, true, true)
        )
        .expect("fixture property allocation")
    );

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::regexp(regexp)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable own regexp method should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_regexp_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "exec".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("RegExp")
        .expect("RegExp.prototype")
        .as_object()
        .expect("RegExp.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "exec",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let units: Vec<u16> = "x".encode_utf16().collect();
    let regexp = JsRegExp::compile(interp.gc_heap_mut(), &units, "").expect("regexp");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::regexp(regexp)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable RegExp.prototype.exec should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_date_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "getTime".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Date")
        .expect("Date.prototype")
        .as_object()
        .expect("Date.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "getTime",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let mut date =
        crate::object::alloc_object_old_for_fixture(interp.gc_heap_mut()).expect("date object");
    assert!(
        object::set_prototype(&mut date, interp.gc_heap_mut(), Some(proto))
            .expect("fixture prototype transition")
    );
    object::set_date_data(&mut date, interp.gc_heap_mut(), 0.0);

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::object(date)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Date.prototype.getTime should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_date_setter_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "setTime".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Date")
        .expect("Date.prototype")
        .as_object()
        .expect("Date.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "setTime",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let mut date =
        crate::object::alloc_object_old_for_fixture(interp.gc_heap_mut()).expect("date object");
    assert!(
        object::set_prototype(&mut date, interp.gc_heap_mut(), Some(proto))
            .expect("fixture prototype transition")
    );
    object::set_date_data(&mut date, interp.gc_heap_mut(), 0.0);

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::object(date)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Date.prototype.setTime should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_typed_array_own_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "map".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let buffer = crate::binary::alloc_local_array_buffer(
        interp.gc_heap_mut(),
        vec![0],
        None,
        None,
        &mut |_| {},
    )
    .expect("array buffer");
    let buffer = crate::binary::JsArrayBuffer::from_local_handle(buffer);
    let typed_array = crate::binary::JsTypedArray::new(
        interp.gc_heap_mut(),
        buffer,
        crate::binary::TypedArrayKind::Int8,
        0,
        1,
    )
    .expect("typed array");
    let mut bag =
        property_dispatch::typed_array_ensure_expando_pub(interp.gc_heap_mut(), &typed_array)
            .expect("typed array expando");
    assert!(
        object::define_own_property_in_place(
            &mut bag,
            interp.gc_heap_mut(),
            "map",
            crate::object::PropertyDescriptor::data(Value::number_i32(1), true, true, true)
        )
        .expect("fixture property allocation")
    );

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame
        .registers
        .set(0, Value::typed_array(typed_array))
        .unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable own typed array method should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_typed_array_callback_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "map".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Int8Array")
        .expect("Int8Array.prototype")
        .as_object()
        .expect("Int8Array.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "map",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let buffer = crate::binary::alloc_local_array_buffer(
        interp.gc_heap_mut(),
        vec![0],
        None,
        None,
        &mut |_| {},
    )
    .expect("array buffer");
    let buffer = crate::binary::JsArrayBuffer::from_local_handle(buffer);
    let typed_array = crate::binary::JsTypedArray::new(
        interp.gc_heap_mut(),
        buffer,
        crate::binary::TypedArrayKind::Int8,
        0,
        1,
    )
    .expect("typed array");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame
        .registers
        .set(0, Value::typed_array(typed_array))
        .unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Int8Array.prototype.map should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_typed_array_slice_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "slice".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Int8Array")
        .expect("Int8Array.prototype")
        .as_object()
        .expect("Int8Array.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "slice",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let buffer = crate::binary::alloc_local_array_buffer(
        interp.gc_heap_mut(),
        vec![0],
        None,
        None,
        &mut |_| {},
    )
    .expect("array buffer");
    let buffer = crate::binary::JsArrayBuffer::from_local_handle(buffer);
    let typed_array = crate::binary::JsTypedArray::new(
        interp.gc_heap_mut(),
        buffer,
        crate::binary::TypedArrayKind::Int8,
        0,
        1,
    )
    .expect("typed array");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame
        .registers
        .set(0, Value::typed_array(typed_array))
        .unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Int8Array.prototype.slice should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_iterator_prototype_non_callable_shadows_helper() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 3, Vec::new())],
        constants: vec![Constant::String {
            utf16: "toArray".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Iterator")
        .expect("Iterator.prototype")
        .as_object()
        .expect("Iterator.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "toArray",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let source = crate::array::from_elements_old_for_fixture(
        interp.gc_heap_mut(),
        [Value::number(NumberValue::from_i32(1))],
    )
    .expect("source array");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::array(source)).unwrap();
    stack.push(frame);
    interp
        .run_get_iterator_regs(&mut stack, 0, 1, 0)
        .expect("array iterator");
    let source = stack[0].registers.get(1).unwrap();
    stack[0].registers.set(0, source).unwrap();

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(2),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Iterator.prototype.toArray should shadow helper");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_map_prototype_non_callable_shadows_builtin_for_each() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "forEach".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Map")
        .expect("Map.prototype")
        .as_object()
        .expect("Map.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "forEach",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let map = crate::collections::alloc_map(interp.gc_heap_mut()).expect("map");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::map(map)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Map.prototype.forEach should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_set_prototype_non_callable_shadows_builtin_for_each() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "forEach".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Set")
        .expect("Set.prototype")
        .as_object()
        .expect("Set.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "forEach",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let set = crate::collections::alloc_set(interp.gc_heap_mut()).expect("set");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::set(set)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Set.prototype.forEach should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_map_prototype_non_callable_shadows_map_method() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "get".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Map")
        .expect("Map.prototype")
        .as_object()
        .expect("Map.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "get",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let map = crate::collections::alloc_map(interp.gc_heap_mut()).expect("map");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::map(map)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Map.prototype.get should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_set_prototype_non_callable_shadows_set_add() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "add".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Set")
        .expect("Set.prototype")
        .as_object()
        .expect("Set.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "add",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let set = crate::collections::alloc_set(interp.gc_heap_mut()).expect("set");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::set(set)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Set.prototype.add should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_weak_map_prototype_non_callable_shadows_weak_map_method() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "get".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("WeakMap")
        .expect("WeakMap.prototype")
        .as_object()
        .expect("WeakMap.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "get",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let weak_map = crate::collections::alloc_weak_map(interp.gc_heap_mut()).expect("weak map");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::weak_map(weak_map)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable WeakMap.prototype.get should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_weak_set_prototype_non_callable_shadows_weak_set_method() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "add".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("WeakSet")
        .expect("WeakSet.prototype")
        .as_object()
        .expect("WeakSet.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "add",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let weak_set = crate::collections::alloc_weak_set(interp.gc_heap_mut()).expect("weak set");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::weak_set(weak_set)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable WeakSet.prototype.add should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_array_buffer_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "slice".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("ArrayBuffer")
        .expect("ArrayBuffer.prototype")
        .as_object()
        .expect("ArrayBuffer.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "slice",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let buffer = crate::binary::alloc_local_array_buffer(
        interp.gc_heap_mut(),
        vec![0],
        None,
        None,
        &mut |_| {},
    )
    .expect("array buffer");
    let buffer = crate::binary::JsArrayBuffer::from_local_handle(buffer);

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::array_buffer(buffer)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable ArrayBuffer.prototype.slice should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_data_view_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "getUint8".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("DataView")
        .expect("DataView.prototype")
        .as_object()
        .expect("DataView.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "getUint8",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let buffer = crate::binary::alloc_local_array_buffer(
        interp.gc_heap_mut(),
        vec![0],
        None,
        None,
        &mut |_| {},
    )
    .expect("array buffer");
    let buffer = crate::binary::JsArrayBuffer::from_local_handle(buffer);
    let view =
        crate::binary::JsDataView::new(interp.gc_heap_mut(), buffer, 0, 1).expect("data view");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::data_view(view)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable DataView.prototype.getUint8 should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_set_prototype_non_callable_shadows_es_set_method() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "union".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Set")
        .expect("Set.prototype")
        .as_object()
        .expect("Set.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "union",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let set = crate::collections::alloc_set(interp.gc_heap_mut()).expect("set");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::set(set)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Set.prototype.union should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_function_own_non_callable_shadows_call() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "target", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "call".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::function(0)).unwrap();
    stack.push(frame);
    let function_value = Value::function(0);
    assert!(
        interp
            .ordinary_set_data_value(
                &mut stack,
                &context,
                function_value,
                &VmPropertyKey::String("call"),
                Value::number_i32(1),
                function_value,
                0,
            )
            .expect("function user property")
    );

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable own function call should shadow builtin");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_function_own_non_callable_shadows_object_method() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "target", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "hasOwnProperty".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::function(0)).unwrap();
    stack.push(frame);
    let function_value = Value::function(0);
    assert!(
        interp
            .ordinary_set_data_value(
                &mut stack,
                &context,
                function_value,
                &VmPropertyKey::String("hasOwnProperty"),
                Value::number_i32(1),
                function_value,
                0,
            )
            .expect("function user property")
    );

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable own hasOwnProperty should shadow Object.prototype");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_null_proto_object_missing_object_method_is_not_callable() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "hasOwnProperty".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut obj = object::alloc_object_old_for_fixture(interp.gc_heap_mut()).expect("object");
    assert!(
        object::set_prototype(&mut obj, interp.gc_heap_mut(), None)
            .expect("fixture prototype transition")
    );

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::object(obj)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("null-prototype object should not inherit Object.prototype methods");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_native_function_object_prototype_non_callable_shadows_builtin() {
    fn noop(_: &mut NativeCtx<'_>, _: ValueWindow<'_>) -> Result<Value, NativeError> {
        Ok(Value::undefined())
    }

    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "hasOwnProperty".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Object")
        .expect("Object.prototype")
        .as_object()
        .expect("Object.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "hasOwnProperty",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );
    let native = native_value_static(interp.gc_heap_mut(), "target", 0, noop).expect("native");

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, native).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Object.prototype.hasOwnProperty should shadow native intercept");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_primitive_object_prototype_non_callable_shadows_builtin() {
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, Vec::new())],
        constants: vec![Constant::String {
            utf16: "hasOwnProperty".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut proto = interp
        .constructor_prototype_value("Object")
        .expect("Object.prototype")
        .as_object()
        .expect("Object.prototype object");
    assert!(
        object::ordinary_set_data_property(
            &mut proto,
            interp.gc_heap_mut(),
            "hasOwnProperty",
            Value::number_i32(1)
        )
        .expect("fixture assignment allocation")
    );

    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, Value::number_i32(1)).unwrap();
    stack.push(frame);

    let err = {
        let staged = interp.do_call_method_value(
            &mut stack,
            &context,
            &[
                Operand::Register(1),
                Operand::Register(0),
                Operand::ConstIndex(0),
                Operand::ConstIndex(0),
            ],
        );
        complete_staged(&mut interp, &mut stack, &context, staged)
    }
    .expect_err("non-callable Object.prototype.hasOwnProperty should shadow primitive intercept");

    assert!(matches!(
        err,
        crate::CommittedValueError::JavaScript(VmError::NotCallable)
    ));
}

#[test]
fn call_method_string_wrapper_replace_own_non_callable_shadows_builtin() {
    fn replacement(_: &mut NativeCtx<'_>, _: ValueWindow<'_>) -> Result<Value, NativeError> {
        Ok(Value::undefined())
    }

    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 4, Vec::new())],
        constants: vec![Constant::String {
            utf16: "replace".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.with_handle_scope(|interp, scope| {
        let proto = interp
            .constructor_prototype_value("String")
            .expect("String.prototype")
            .as_object()
            .expect("String.prototype object");
        let mut obj =
            object::alloc_object_old_for_fixture(interp.gc_heap_mut()).expect("string wrapper");
        assert!(
            object::set_prototype(&mut obj, interp.gc_heap_mut(), Some(proto))
                .expect("fixture prototype transition")
        );
        let obj_anchor = interp.push_iteration_anchor(Value::object(obj)) - 1;
        let data = JsString::from_str("abc", interp.gc_heap_mut()).expect("string data");
        obj = interp
            .iteration_anchor(obj_anchor)
            .as_object()
            .expect("rooted string wrapper");
        object::set_string_data(&mut obj, interp.gc_heap_mut(), data)
            .expect("string-wrapper fixture allocation");
        assert!(
            object::ordinary_set_data_property(
                &mut obj,
                interp.gc_heap_mut(),
                "replace",
                Value::number_i32(1)
            )
            .expect("fixture assignment allocation")
        );
        let search = Value::string(JsString::from_str("a", interp.gc_heap_mut()).expect("search"));
        let search = interp.scoped_value(scope, search);
        let repl =
            native_value_static(interp.gc_heap_mut(), "replacement", 1, replacement).expect("repl");
        let repl = interp.scoped_value(scope, repl);
        let context = interp
            .link_module(
                module.clone(),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("valid bytecode fixture");
        let mut stack: crate::test_support::FrameChainFixture =
            crate::test_support::FrameChainFixture::new();
        let mut frame = interp
            .test_frame_for_function(&module.functions[0])
            .unwrap();
        frame
            .registers
            .set(0, interp.iteration_anchor(obj_anchor))
            .unwrap();
        frame
            .registers
            .set(1, interp.escape_scoped(search))
            .unwrap();
        frame.registers.set(2, interp.escape_scoped(repl)).unwrap();
        stack.push(frame);

        let err = {
            let staged = interp.do_call_method_value(
                &mut stack,
                &context,
                &[
                    Operand::Register(3),
                    Operand::Register(0),
                    Operand::ConstIndex(0),
                    Operand::ConstIndex(2),
                    Operand::Register(1),
                    Operand::Register(2),
                ],
            );
            complete_staged(interp, &mut stack, &context, staged)
        }
        .expect_err("non-callable own String wrapper replace should shadow builtin");

        assert!(matches!(
            err,
            crate::CommittedValueError::JavaScript(VmError::NotCallable)
        ));
        interp.pop_iteration_anchors_to(obj_anchor);
    })
}

#[test]
fn array_symbol_iterator_factory_uses_native_rooted_iterator_allocation() {
    let module = module_with(Vec::new(), 2);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let source = crate::array::from_elements_old_for_fixture(
        interp.gc_heap_mut(),
        [Value::number(NumberValue::from_i32(21))],
    )
    .unwrap();
    let factory = make_array_iterator_factory(source, interp.gc_heap_mut()).unwrap();
    let Some(native) = (factory).as_native_function() else {
        panic!("Array iterator factory should be native");
    };
    let call = native.call_target(interp.gc_heap());
    let before = interp.gc_heap_mut().stats().old_allocated_bytes;
    let call_info = NativeCallInfo::call(Value::undefined());
    let result = NativeCtx::with_host_context(&mut interp, call_info, Some(&context), |ctx| {
        call.invoke(ctx, ValueWindow::from(&[]))
            .expect("invoke iterator factory")
    });

    let after = interp.gc_heap_mut().stats().old_allocated_bytes;
    assert!(
        after > before,
        "Array[Symbol.iterator] factory should allocate iterator state in non-moving old space"
    );
    let Some(iter) = (result).as_iterator() else {
        panic!("factory should return an iterator");
    };
    let (array, index) = interp.gc_heap().read_payload(iter, |state| match &**state {
        IteratorState::Array { array, index, .. } => (*array, *index),
        _ => panic!("factory should create an array iterator"),
    });
    assert_eq!(array, source);
    assert_eq!(index, 0);
}

#[test]
fn iterator_to_list_map_pairs_use_runtime_rooted_array_allocation() {
    let module = module_with(Vec::new(), 4);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let map = crate::collections::alloc_map(interp.gc_heap_mut()).unwrap();
    crate::collections::map_set(
        map,
        interp.gc_heap_mut(),
        Value::number(NumberValue::from_i32(3)),
        Value::number(NumberValue::from_i32(30)),
    )
    .unwrap();
    let map_value = Value::map(map);
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;

    let mut stack = crate::test_support::FrameChainFixture::new();
    let entries = with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        interp.iterator_to_list_sync(&context, stack, &map_value)
    })
    .expect("map entries");

    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "iterator_to_list_sync Map fast path should allocate pair arrays through runtime roots"
    );
    let Some(pair) = entries.first().and_then(|v| v.as_array()) else {
        panic!("expected pair array");
    };
    assert_eq!(
        crate::array::get(pair, interp.gc_heap(), 0),
        Value::number(NumberValue::from_i32(3))
    );
    assert_eq!(
        crate::array::get(pair, interp.gc_heap(), 1),
        Value::number(NumberValue::from_i32(30))
    );
}

#[test]
fn iterator_result_record_uses_runtime_rooted_young_allocation() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let value = Value::number(NumberValue::from_i32(44));
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;

    let result = interp.make_iterator_result(value, true).unwrap();

    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "IteratorResult records should allocate through runtime roots"
    );
    let Some(record) = (result).as_object() else {
        panic!("IteratorResult should be an object");
    };
    assert_eq!(object::get(record, interp.gc_heap(), "value"), Some(value));
    assert_eq!(
        object::get(record, interp.gc_heap(), "done"),
        Some(Value::boolean(true))
    );
}

#[test]
fn new_collection_map_uses_root_aware_allocation_with_frame_roots() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let pair = crate::array::from_elements_old_for_fixture(
        interp.gc_heap_mut(),
        [
            Value::number(NumberValue::from_i32(1)),
            Value::number(NumberValue::from_i32(10)),
        ],
    )
    .unwrap();
    let seed =
        crate::array::from_elements_old_for_fixture(interp.gc_heap_mut(), [Value::array(pair)])
            .unwrap();
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 3, Vec::new())],
        constants: vec![Constant::String {
            utf16: "Map".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(1, Value::array(seed)).unwrap();
    stack.push(frame);

    let before_alloc = interp.gc_heap_mut().stats().new_allocated_bytes;
    let before_reserved = interp.gc_heap_mut().stats().old_allocated_bytes;
    interp
        .run_new_collection_regs(&context, &mut stack, 0, 0, 0, 1)
        .unwrap();
    let after_alloc = interp.gc_heap_mut().stats().new_allocated_bytes;
    let after_reserved = interp.gc_heap_mut().stats().old_allocated_bytes;

    assert!(
        after_alloc > before_alloc,
        "NewCollection Map should allocate the map body in young space"
    );
    assert!(
        after_reserved > before_reserved,
        "NewCollection Map should grow backing storage through the root-aware path"
    );
    let Some(map) = (stack[0].registers.get(0).unwrap()).as_map() else {
        panic!("NewCollection Map should write a Map");
    };
    assert_eq!(
        crate::collections::map_get(
            map,
            interp.gc_heap(),
            &Value::number(NumberValue::from_i32(1))
        ),
        Some(Value::number(NumberValue::from_i32(10)))
    );
}

#[test]
fn bytecode_new_error_uses_young_allocation_with_frame_roots() {
    let mut module = module_with(
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadUndefined,
                operands: vec![Operand::Register(1)],
            },
            Instruction {
                pc: 1,
                op: Op::NewError,
                operands: vec![
                    Operand::Register(0),
                    Operand::ConstIndex(0),
                    Operand::Register(1),
                ],
            },
            Instruction {
                pc: 2,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
        2,
    );
    module.constants.push(Constant::String {
        utf16: "Error".encode_utf16().collect(),
    });
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let Some(obj) = (interp.run(&context).unwrap()).as_object() else {
        panic!("NewError should return an object");
    };
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "NewError should allocate the error instance in young space"
    );
    assert!(crate::object::get_own_descriptor(obj, interp.gc_heap(), "message").is_none());
}

#[test]
fn vm_error_throwable_uses_stack_rooted_allocation() {
    let module = module_with(Vec::new(), 1);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    stack.push(
        interp
            .test_frame_for_function(&module.functions[0])
            .unwrap(),
    );
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;

    let error = interp
        .vm_error_to_throwable_with_stack_roots(None, &stack, &VmError::TypeMismatch)
        .expect("throwable allocation succeeds")
        .as_object()
        .expect("TypeMismatch should convert to a throwable object");

    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "VM error throwable conversion should allocate through stack roots"
    );
    let message_value = object::get(error, interp.gc_heap(), "message");
    let heap_ref = interp.gc_heap();
    let message = message_value
        .as_ref()
        .and_then(|v| v.as_string(heap_ref))
        .expect("message string");
    assert!(message.to_lossy_string(heap_ref).contains("type mismatch"));
}

#[test]
fn oom_throwable_uses_range_error_prototype() {
    let module = module_with(Vec::new(), 1);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    stack.push(
        interp
            .test_frame_for_function(&module.functions[0])
            .unwrap(),
    );

    let error = interp
        .vm_error_to_throwable_with_stack_roots(
            None,
            &stack,
            &VmError::OutOfMemory {
                requested_bytes: 160,
                heap_limit_bytes: 2 * 1024 * 1024,
            },
        )
        .expect("throwable allocation succeeds")
        .as_object()
        .expect("OutOfMemory should convert to a throwable object");

    assert!(object::has_in_proto_chain(
        error,
        interp.gc_heap(),
        interp.error_classes.prototype(ErrorKind::RangeError)
    ));
}

#[test]
fn host_rooted_object_and_array_helpers_use_young_allocation() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;

    let host = interp.with_handle_scope(|interp, scope| {
        let host = interp.scoped_object_bare(scope).unwrap();
        let one = interp.scoped_value(scope, Value::number_i32(1));
        let array = interp.scoped_array_from(scope, &[one]).unwrap();
        interp.scoped_set(scope, host, "items", array).unwrap();
        interp.escape_scoped(host).as_object().unwrap()
    });

    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "host-rooted object and array helpers should allocate in young space"
    );
    assert!(object::get(host, interp.gc_heap(), "items").is_some_and(|v| v.is_array()));
}

#[test]
fn bytecode_new_weak_ref_uses_young_allocation_with_frame_roots() {
    let module = module_with(
        vec![
            Instruction {
                pc: 0,
                op: Op::NewObject,
                operands: vec![Operand::Register(1)],
            },
            Instruction {
                pc: 1,
                op: Op::NewWeakRef,
                operands: vec![Operand::Register(0), Operand::Register(1)],
            },
            Instruction {
                pc: 2,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
        2,
    );
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    assert!(interp.run(&context).unwrap().is_weak_ref());
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "NewWeakRef should allocate the weak-ref body in young space"
    );
}

#[test]
fn bytecode_new_finalization_registry_uses_young_allocation_with_frame_roots() {
    let cleanup = test_function(1, "cleanup", 1, 1, Vec::new());
    let main_code = vec![
        Instruction {
            pc: 0,
            op: Op::MakeFunction,
            operands: vec![Operand::Register(1), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 1,
            op: Op::NewFinalizationRegistry,
            operands: vec![Operand::Register(0), Operand::Register(1)],
        },
        Instruction {
            pc: 2,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, main_code), cleanup],
        constants: vec![Constant::FunctionId { index: 1 }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    assert!(interp.run(&context).unwrap().is_finalization_registry());
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "NewFinalizationRegistry should allocate the registry body in young space"
    );
}

#[test]
fn direct_bytecode_async_call_window_populates_parameters() {
    let mut callee = test_function(
        1,
        "async_callee",
        1,
        1,
        vec![Instruction {
            pc: 0,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        }],
    );
    callee.is_async = true;
    let main_code = vec![
        Instruction {
            pc: 0,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(1), Operand::Imm32(144)],
        },
        Instruction {
            pc: 1,
            op: Op::MakeFunction,
            operands: vec![Operand::Register(2), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 2,
            op: Op::Call,
            operands: vec![
                Operand::Register(0),
                Operand::Register(2),
                Operand::ConstIndex(1),
                Operand::Register(1),
            ],
        },
        Instruction {
            pc: 3,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 3, main_code), callee],
        constants: vec![Constant::FunctionId { index: 1 }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let Some(promise) = (interp.run(&context).unwrap()).as_promise() else {
        panic!("expected async function call to return a promise");
    };
    // Result promises live in old space (bodies must not move under
    // handle copies held across allocations); the state must survive
    // a full collection.
    interp.force_gc().expect("force GC");
    assert_eq!(
        promise.state(interp.gc_heap()),
        crate::promise::PromiseState::Fulfilled(Value::number(NumberValue::Smi(144)))
    );
}

#[test]
fn async_generator_method_uses_stack_rooted_capability_allocation() {
    let main = test_function(0, "<main>", 0, 1, Vec::new());
    let generator_body = test_function(
        1,
        "async_generator_body",
        0,
        1,
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadInt32,
                operands: vec![Operand::Register(0), Operand::Imm32(91)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
    );
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![main.clone(), generator_body.clone()],
        constants: vec![Constant::String {
            utf16: "next".encode_utf16().collect(),
        }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let body_frame = interp.test_frame_for_function(&generator_body).unwrap();
    let body_frame = interp.park_active_frame(&body_frame);
    let generator =
        crate::generator::JsGenerator::new(interp.gc_heap_mut(), body_frame).expect("gen");
    generator.set_async(interp.gc_heap_mut(), true);
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp.test_frame_for_function(&main).unwrap();
    frame.registers.set(0, Value::generator(generator)).unwrap();
    stack.push(frame);

    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        {
            let staged = interp.do_call_method_value(
                stack,
                &context,
                &[
                    Operand::Register(0),
                    Operand::Register(0),
                    Operand::ConstIndex(0),
                    Operand::ConstIndex(0),
                ],
            );
            complete_staged(interp, stack, &context, staged)
        }
        .expect("async generator next");
    });
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;

    assert!(
        after > before,
        "async generator method should allocate its pending capability through stack roots"
    );
    assert!(stack[0].registers.get(0).unwrap().is_promise());
}

#[test]
fn primitive_wrapper_boxing_uses_stack_rooted_young_allocation() {
    let main = test_function(0, "<main>", 0, 1, Vec::new());
    let callee = test_function(1, "sloppy_callee", 0, 1, Vec::new());
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![main.clone(), callee],
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    stack.push(interp.test_frame_for_function(&main).unwrap());
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;

    let boxed_this = interp
        .this_for_bytecode_call_stack_rooted(
            context.exec_function(1).expect("callee"),
            &stack,
            Value::number(NumberValue::from_i32(33)),
        )
        .expect("boxed this");
    assert!(boxed_this.is_object());
    let primitive_string =
        Value::string(crate::JsString::from_str("abc", interp.gc_heap_mut()).unwrap());
    let property_base = interp
        .with_allocation_roots(&stack, |vm| vm.box_primitive(primitive_string))
        .unwrap()
        .as_object()
        .unwrap();
    let payload = crate::object::string_data(property_base, interp.gc_heap()).unwrap();
    assert_eq!(payload.to_lossy_string(interp.gc_heap()), "abc");

    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "primitive wrapper boxing should allocate through stack-rooted young allocation"
    );
}

#[test]
fn top_level_async_entry_returns_the_awaited_completion() {
    let mut main = test_function(
        0,
        "<main>",
        0,
        1,
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadInt32,
                operands: vec![Operand::Register(0), Operand::Imm32(512)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
    );
    main.is_async = true;
    main.is_module = true;
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![main],
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    assert_eq!(
        interp.run(&context).unwrap(),
        Value::number(NumberValue::Smi(512))
    );
}

#[test]
fn promise_fulfilled_of_allocates_the_body_in_old_space() {
    let main_code = vec![
        Instruction {
            pc: 0,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(1), Operand::Imm32(211)],
        },
        Instruction {
            pc: 1,
            op: Op::PromiseFulfilledOf,
            operands: vec![Operand::Register(0), Operand::Register(1)],
        },
        Instruction {
            pc: 2,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, main_code)],
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let Some(promise) = (interp.run(&context).unwrap()).as_promise() else {
        panic!("expected promise");
    };
    // Promise bodies allocate in old space: handle copies escape into
    // Rust locals across later allocations (combinators, reactions),
    // and a moving young body under a fixed copy was the
    // use-after-move family. The body must survive a full scavenge
    // untouched.
    interp.force_gc().expect("force GC");
    assert_eq!(
        promise.state(interp.gc_heap()),
        crate::promise::PromiseState::Fulfilled(Value::number(NumberValue::Smi(211)))
    );
}

#[test]
fn await_non_promise_queues_its_resumption_at_once() {
    let mut function = test_function(0, "async_body", 0, 1, Vec::new());
    function.is_async = true;
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![function],
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let result_promise =
        promise_dispatch::pending_runtime_rooted(&mut interp).expect("result promise");
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    interp.frame_set_async_state(&mut frame, AsyncFrameState { result_promise });
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    stack.push(frame);
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        interp
            .do_await(stack, &context, 0, Value::number(NumberValue::Smi(307)))
            .expect("await");
    });

    // The wrapper promise would be fulfilled at once, so its reaction job is
    // the resumption itself, queued without the promise.
    assert!(
        interp.microtasks.has_pending_sync(),
        "Await of a non-promise queues its resumption at once"
    );
    assert!(stack.is_empty(), "await should park the active frame");
}

#[test]
fn promise_new_uses_stack_rooted_capability_allocation() {
    fn executor(_: &mut NativeCtx<'_>, _: ValueWindow<'_>) -> Result<Value, NativeError> {
        Ok(Value::undefined())
    }

    let module = module_with(Vec::new(), 3);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let executor_value =
        native_value_static(interp.gc_heap_mut(), "executor", 2, executor).expect("executor");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(1, executor_value).unwrap();
    stack.push(frame);
    let operands = vec![
        Operand::Register(0),
        Operand::Register(1),
        Operand::Register(2),
    ];
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;

    with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        interp.run_promise_new_operands(&context, stack, operands.as_slice())
    })
    .expect("PromiseNew");

    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "PromiseNew should allocate its promise/capability through stack-rooted young allocation"
    );
    assert!(stack[0].registers.get(0).unwrap().is_promise());
}

#[test]
fn dynamic_import_rejection_uses_stack_rooted_promise_allocation() {
    let module = module_with(Vec::new(), 3);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame
        .registers
        .set(1, Value::number(NumberValue::Smi(12)))
        .unwrap();
    frame.registers.set(2, Value::undefined()).unwrap();
    stack.push(frame);
    let operands = vec![
        Operand::Register(0),
        Operand::Register(1),
        Operand::Register(2),
    ];
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;

    interp
        .run_import_namespace_dynamic_operands(&context, &mut stack, 0, operands.as_slice())
        .expect("dynamic import");

    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "dynamic import rejection should allocate the TypeError and promise body through stack roots"
    );
    let Some(promise) = (stack[0].registers.get(0).unwrap()).as_promise() else {
        panic!("expected promise");
    };
    let crate::promise::PromiseState::Rejected(reason_value) = promise.state(interp.gc_heap())
    else {
        panic!("expected TypeError rejection object");
    };
    let reason = reason_value
        .as_object()
        .expect("expected TypeError rejection object");
    let msg = object::get(reason, interp.gc_heap(), "message");
    let heap_ref = interp.gc_heap();
    let message = msg
        .as_ref()
        .and_then(|v| v.as_string(heap_ref))
        .expect("message string");
    // §13.3.10: the numeric specifier is coerced via ToString to
    // "12", then rejected because no module resolves under that
    // name (no loader is installed in this test).
    assert!(
        message
            .to_lossy_string(heap_ref)
            .contains("module not resolvable")
    );
}

#[test]
fn direct_bytecode_construct_window_populates_arguments_object() {
    let mut ctor = test_function(
        1,
        "Ctor",
        0,
        1,
        vec![
            Instruction {
                pc: 0,
                op: Op::CollectArguments,
                operands: vec![Operand::Register(0), Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
    );
    ctor.needs_arguments = true;
    let main_code = vec![
        Instruction {
            pc: 0,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(1), Operand::Imm32(55)],
        },
        Instruction {
            pc: 1,
            op: Op::LoadInt32,
            operands: vec![Operand::Register(2), Operand::Imm32(89)],
        },
        Instruction {
            pc: 2,
            op: Op::MakeFunction,
            operands: vec![Operand::Register(3), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 3,
            op: Op::New,
            operands: vec![
                Operand::Register(0),
                Operand::Register(3),
                Operand::ConstIndex(2),
                Operand::Register(2),
                Operand::Register(1),
            ],
        },
        Instruction {
            pc: 4,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 4, main_code), ctor],
        constants: vec![Constant::FunctionId { index: 1 }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let Some(args) = (interp.run(&context).unwrap()).as_object() else {
        panic!("expected constructor-returned arguments object");
    };
    assert_eq!(
        object::get(args, interp.gc_heap(), "0"),
        Some(Value::number(NumberValue::Smi(89)))
    );
    assert_eq!(
        object::get(args, interp.gc_heap(), "1"),
        Some(Value::number(NumberValue::Smi(55)))
    );
}

#[test]
fn direct_bytecode_construct_receiver_uses_young_allocation_with_frame_roots() {
    let ctor = test_function(
        1,
        "Ctor",
        0,
        1,
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadThis,
                operands: vec![Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
    );
    let main_code = vec![
        Instruction {
            pc: 0,
            op: Op::MakeFunction,
            operands: vec![Operand::Register(1), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 1,
            op: Op::New,
            operands: vec![
                Operand::Register(0),
                Operand::Register(1),
                Operand::ConstIndex(0),
            ],
        },
        Instruction {
            pc: 2,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, main_code), ctor],
        constants: vec![Constant::FunctionId { index: 1 }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    assert!(interp.run(&context).unwrap().is_object());
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "ordinary bytecode constructor receiver should allocate in young space"
    );
}

#[test]
fn bound_bytecode_construct_receiver_uses_young_allocation_with_frame_roots() {
    let ctor = test_function(
        1,
        "Ctor",
        0,
        1,
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadThis,
                operands: vec![Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
    );
    let main_code = vec![
        Instruction {
            pc: 0,
            op: Op::MakeFunction,
            operands: vec![Operand::Register(1), Operand::ConstIndex(0)],
        },
        Instruction {
            pc: 1,
            op: Op::LoadUndefined,
            operands: vec![Operand::Register(2)],
        },
        Instruction {
            pc: 2,
            op: Op::BindFunction,
            operands: vec![
                Operand::Register(3),
                Operand::Register(1),
                Operand::Register(2),
                Operand::ConstIndex(0),
            ],
        },
        Instruction {
            pc: 3,
            op: Op::New,
            operands: vec![
                Operand::Register(0),
                Operand::Register(3),
                Operand::ConstIndex(0),
            ],
        },
        Instruction {
            pc: 4,
            op: Op::Return,
            operands: vec![Operand::Register(0)],
        },
    ];
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 4, main_code), ctor],
        constants: vec![Constant::FunctionId { index: 1 }],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    assert!(interp.run(&context).unwrap().is_object());
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "bound bytecode constructor receiver should allocate in young space"
    );
}

#[test]
fn comparison_branch_preserves_destination_and_charges_each_opcode() {
    use Operand::{Imm32, Register};
    for (branch, limit, condition, taken) in [
        (Op::JumpIfFalse, 2, 0, false),
        (Op::JumpIfFalse, 1, 0, true),
        (Op::JumpIfTrue, 1, 0, false),
        (Op::JumpIfTrue, 2, 0, true),
        // The comparison is true, but the jump reads a different register.
        (Op::JumpIfFalse, 2, 1, true),
    ] {
        let module = module_with(
            vec![
                Instruction {
                    pc: 0,
                    op: Op::LoadInt32,
                    operands: vec![Register(2), Imm32(1)],
                },
                Instruction {
                    pc: 1,
                    op: Op::LoadFalse,
                    operands: vec![Register(1)],
                },
                Instruction {
                    pc: 2,
                    op: Op::LessThanImm,
                    operands: vec![Register(0), Register(2), Imm32(limit)],
                },
                Instruction {
                    pc: 3,
                    op: branch,
                    operands: vec![Imm32(1), Register(condition)],
                },
                Instruction {
                    pc: 4,
                    op: Op::Return,
                    operands: vec![Register(0)],
                },
                Instruction {
                    pc: 5,
                    op: Op::ReturnUndefined,
                    operands: vec![],
                },
            ],
            3,
        );
        let mut interp = Interpreter::new().unwrap();
        let context = interp.link_module(module, Default::default()).unwrap();
        let expected = if taken {
            Value::undefined()
        } else {
            Value::boolean(limit > 1)
        };
        assert_eq!(interp.run(&context).unwrap(), expected);
        assert_eq!(interp.work_budget_stats().work_units_executed, 5);
        // Reject immediately before the conditional jump would execute.
        interp.set_work_budget(WorkBudget {
            on_exceeded: WorkBudgetExceededAction::Reject,
            max_work_units_per_turn: Some(3),
            ..WorkBudget::default()
        });
        let err = interp.run(&context).unwrap_err();
        assert!(matches!(err.error, VmError::BudgetExceeded));
    }
}

#[test]
fn work_budget_stats_record_work_and_budget_observations() {
    let module = module_with(
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadUndefined,
                operands: vec![Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
        1,
    );
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.set_work_budget(WorkBudget {
        max_work_units_per_turn: Some(1),
        ..WorkBudget::default()
    });
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    assert_eq!(interp.run(&context).unwrap(), Value::undefined());
    let stats = interp.work_budget_stats();
    assert_eq!(stats.turns_started, 1);
    assert_eq!(stats.turns_finished, 1);
    assert!(stats.work_units_executed >= 2);
    assert!(stats.max_turn_work_units >= 2);
    assert_eq!(stats.budget_limit_observations, 1);
    assert_eq!(stats.max_stack_depth_observed, 1);
}

#[test]
fn work_budget_can_reject_on_work_limit() {
    let module = module_with(
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadUndefined,
                operands: vec![Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
        1,
    );
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.set_work_budget(WorkBudget {
        on_exceeded: WorkBudgetExceededAction::Reject,
        max_work_units_per_turn: Some(0),
        ..WorkBudget::default()
    });
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let err = interp.run(&context).unwrap_err();
    assert!(matches!(err.error, VmError::BudgetExceeded));
    let stats = interp.work_budget_stats();
    assert_eq!(stats.budget_rejections, 1);
    assert_eq!(stats.budget_limit_observations, 1);
}

#[test]
fn work_budget_stats_record_heap_allocations() {
    let module = module_with(
        vec![
            Instruction {
                pc: 0,
                op: Op::NewObject,
                operands: vec![Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
        1,
    );
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    assert!(interp.run(&context).unwrap().is_object());
    let stats = interp.work_budget_stats();
    assert!(stats.allocated_objects_observed >= 1);
    assert!(stats.allocated_bytes_observed > 0);
    assert!(stats.max_turn_allocated_bytes > 0);
    assert!(stats.max_live_heap_bytes > 0);
}

#[test]
fn bytecode_new_object_uses_young_allocation_with_frame_roots() {
    let module = module_with(
        vec![
            Instruction {
                pc: 0,
                op: Op::NewObject,
                operands: vec![Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
        1,
    );
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    assert!(interp.run(&context).unwrap().is_object());
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "NewObject should allocate the object body in young space"
    );
}

#[test]
fn bytecode_new_array_uses_young_allocation_with_frame_roots() {
    let module = module_with(
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadInt32,
                operands: vec![Operand::Register(0), Operand::Imm32(42)],
            },
            Instruction {
                pc: 1,
                op: Op::NewArray,
                operands: vec![
                    Operand::Register(1),
                    Operand::ConstIndex(1),
                    Operand::Register(0),
                ],
            },
            Instruction {
                pc: 2,
                op: Op::Return,
                operands: vec![Operand::Register(1)],
            },
        ],
        2,
    );
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    assert!(interp.run(&context).unwrap().is_array());
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;
    assert!(
        after > before,
        "NewArray should allocate the array body in young space"
    );
}

#[test]
fn bytecode_array_push_uses_root_aware_growth_with_frame_roots() {
    let module = module_with(
        vec![
            Instruction {
                pc: 0,
                op: Op::ArrayPush,
                operands: vec![Operand::Register(0), Operand::Register(1)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
        3,
    );
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.gc_heap_mut().set_gc_stress(0, false);
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .expect("published frame");
    let (old_array, old_child, old_sentinel, old_slab) = interp
        .with_handle_scope(|interp, scope| {
            let child = interp.scoped_object(scope)?;
            let value = interp.escape_scoped(child);
            let value = interp.allocate_array_in_active_realm(
                [
                    value,
                    Value::number_i32(2),
                    Value::number_i32(3),
                    Value::number_i32(4),
                ],
                otter_gc::SitePlacement::Young(0),
            )?;
            let array = interp.scoped_value(scope, value);
            let sentinel = interp.scoped_object(scope)?;
            frame.registers.set(0, interp.escape_scoped(array)).unwrap();
            frame.registers.set(1, interp.escape_scoped(child)).unwrap();
            // This object is absent from the array and the pending push. Only
            // the published frame can keep it live during the slab allocation.
            frame
                .registers
                .set(2, interp.escape_scoped(sentinel))
                .unwrap();
            let array = frame.registers.get(0).unwrap().as_array().unwrap();
            let slab = interp.gc_heap().read_payload(array, |body| body.slab);
            assert!(unsafe { (*slab.as_header_ptr()).is_young() });
            Ok::<_, VmError>((
                array.offset(),
                frame
                    .registers
                    .get(1)
                    .unwrap()
                    .as_object()
                    .unwrap()
                    .offset(),
                frame
                    .registers
                    .get(2)
                    .unwrap()
                    .as_object()
                    .unwrap()
                    .offset(),
                slab.offset(),
            ))
        })
        .expect("young growth inputs");
    let mut stack = crate::test_support::FrameChainFixture::new();
    stack.push(frame);
    interp.gc_heap_mut().set_gc_stress(1, false);
    let result = with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        let before = interp.gc_heap_mut().gc_stats().clone();
        let frame = std::ptr::from_mut(&mut stack[0]);
        let result = crate::test_support::resume_prepared_frame(interp, stack, &context, frame)
            .expect("bytecode ArrayPush and Return");
        let after = interp.gc_heap_mut().gc_stats().clone();
        assert_eq!(after.minor_gc_cycles, before.minor_gc_cycles + 1);
        assert!(after.minor_root_slots_scanned > before.minor_root_slots_scanned);
        assert!(after.minor_slot_updates >= before.minor_slot_updates + 3);
        let slab_tag = crate::array::elements::ELEMENT_SLAB_BODY_TYPE_TAG as usize;
        assert_eq!(
            after.by_type[slab_tag].alloc_count_total,
            before.by_type[slab_tag].alloc_count_total + 1,
            "ArrayPush must allocate exactly one replacement slab"
        );
        result
    });
    let frame = stack.pop().expect("retained fixture windows");
    let array = result.as_array().expect("grown array result");
    assert_eq!(result, frame.registers.get(0).unwrap());
    assert_ne!(array.offset(), old_array, "growth evacuated the owner");
    assert_ne!(
        frame
            .registers
            .get(1)
            .unwrap()
            .as_object()
            .unwrap()
            .offset(),
        old_child
    );
    assert_ne!(
        frame
            .registers
            .get(2)
            .unwrap()
            .as_object()
            .unwrap()
            .offset(),
        old_sentinel
    );
    assert_ne!(
        frame.registers.get(1).unwrap(),
        frame.registers.get(2).unwrap()
    );
    let values = crate::array::with_elements(array, interp.gc_heap(), |elements| elements.to_vec());
    assert_eq!(
        values,
        vec![
            frame.registers.get(1).unwrap(),
            Value::number_i32(2),
            Value::number_i32(3),
            Value::number_i32(4),
            frame.registers.get(1).unwrap(),
        ]
    );
    interp.gc_heap().read_payload(array, |body| {
        assert_ne!(body.slab.offset(), old_slab);
        assert!(body.element_cache_is_current());
        assert!(unsafe { (*body.slab.as_header_ptr()).is_young() });
    });
    // Reading the unrelated object's body also detects a stale frame-only root.
    assert_ne!(
        crate::object::shape_id(
            frame.registers.get(2).unwrap().as_object().unwrap(),
            interp.gc_heap()
        ),
        crate::object::ShapeId::UNASSIGNED
    );
}

#[test]
fn bytecode_store_element_uses_root_aware_growth_with_frame_roots() {
    let module = module_with(
        vec![
            Instruction {
                pc: 0,
                op: Op::StoreElement,
                operands: vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::Register(2),
                ],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
        4,
    );
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.gc_heap_mut().set_gc_stress(0, false);
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .expect("published frame");
    let (old_array, old_child, old_sentinel, old_slab) = interp
        .with_handle_scope(|interp, scope| {
            let child = interp.scoped_object(scope)?;
            let value = interp.escape_scoped(child);
            let value = interp.allocate_array_in_active_realm(
                [
                    value,
                    Value::number_i32(2),
                    Value::number_i32(3),
                    Value::number_i32(4),
                ],
                otter_gc::SitePlacement::Young(0),
            )?;
            let array = interp.scoped_value(scope, value);
            let sentinel = interp.scoped_object(scope)?;
            frame.registers.set(0, interp.escape_scoped(array)).unwrap();
            frame.registers.set(1, Value::number_i32(4)).unwrap();
            frame.registers.set(2, interp.escape_scoped(child)).unwrap();
            // The growth operation never receives this object's word. Its
            // sole owner is the collector's published frame-root provider.
            frame
                .registers
                .set(3, interp.escape_scoped(sentinel))
                .unwrap();
            let array = frame.registers.get(0).unwrap().as_array().unwrap();
            let slab = interp.gc_heap().read_payload(array, |body| body.slab);
            assert!(unsafe { (*slab.as_header_ptr()).is_young() });
            Ok::<_, VmError>((
                array.offset(),
                frame
                    .registers
                    .get(2)
                    .unwrap()
                    .as_object()
                    .unwrap()
                    .offset(),
                frame
                    .registers
                    .get(3)
                    .unwrap()
                    .as_object()
                    .unwrap()
                    .offset(),
                slab.offset(),
            ))
        })
        .expect("young growth inputs");
    let mut stack = crate::test_support::FrameChainFixture::new();
    stack.push(frame);
    interp.gc_heap_mut().set_gc_stress(1, false);
    let result = with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        let before = interp.gc_heap_mut().gc_stats().clone();
        let frame = std::ptr::from_mut(&mut stack[0]);
        let result = crate::test_support::resume_prepared_frame(interp, stack, &context, frame)
            .expect("bytecode StoreElement and Return");
        let after = interp.gc_heap_mut().gc_stats().clone();
        assert_eq!(after.minor_gc_cycles, before.minor_gc_cycles + 1);
        assert!(after.minor_root_slots_scanned > before.minor_root_slots_scanned);
        assert!(after.minor_slot_updates >= before.minor_slot_updates + 3);
        let slab_tag = crate::array::elements::ELEMENT_SLAB_BODY_TYPE_TAG as usize;
        assert_eq!(
            after.by_type[slab_tag].alloc_count_total,
            before.by_type[slab_tag].alloc_count_total + 1,
            "StoreElement must allocate exactly one replacement slab"
        );
        result
    });
    let frame = stack.pop().expect("retained fixture windows");
    let array = result.as_array().expect("grown array result");
    assert_eq!(result, frame.registers.get(0).unwrap());
    assert_ne!(array.offset(), old_array, "growth evacuated the owner");
    assert_ne!(
        frame
            .registers
            .get(2)
            .unwrap()
            .as_object()
            .unwrap()
            .offset(),
        old_child
    );
    assert_ne!(
        frame
            .registers
            .get(3)
            .unwrap()
            .as_object()
            .unwrap()
            .offset(),
        old_sentinel
    );
    assert_ne!(
        frame.registers.get(2).unwrap(),
        frame.registers.get(3).unwrap()
    );
    let values = crate::array::with_elements(array, interp.gc_heap(), |elements| elements.to_vec());
    assert_eq!(
        values,
        vec![
            frame.registers.get(2).unwrap(),
            Value::number_i32(2),
            Value::number_i32(3),
            Value::number_i32(4),
            frame.registers.get(2).unwrap(),
        ]
    );
    interp.gc_heap().read_payload(array, |body| {
        assert_ne!(body.slab.offset(), old_slab);
        assert!(body.element_cache_is_current());
        assert!(unsafe { (*body.slab.as_header_ptr()).is_young() });
    });
    assert_ne!(
        crate::object::shape_id(
            frame.registers.get(3).unwrap().as_object().unwrap(),
            interp.gc_heap()
        ),
        crate::object::ShapeId::UNASSIGNED
    );
}

#[test]
fn work_budget_stats_record_host_ops_and_external_bytes() {
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    interp.set_work_budget(WorkBudget {
        max_host_ops_per_turn: Some(0),
        max_external_bytes: Some(0),
        ..WorkBudget::default()
    });

    interp.begin_work_budget_turn();
    interp.record_runtime_host_op_enqueued();
    let external = interp.gc_heap_mut().reserve_external(64).unwrap();
    interp.finish_work_budget_turn();

    let stats = interp.work_budget_stats();
    assert_eq!(stats.host_ops_enqueued, 1);
    assert_eq!(stats.max_turn_host_ops, 1);
    assert!(stats.max_external_bytes_observed >= 64);
    assert!(stats.budget_limit_observations >= 1);
    drop(external);
}

#[test]
fn missing_return_is_rejected_at_verification() {
    // A body whose end is reachable can no longer reach the interpreter:
    // mandatory verification refuses it before linking. Build the function
    // directly so the fixture helper's terminator cap does not apply.
    let mut module = module_with(Vec::new(), 0);
    module.functions[0].code = vec![Instruction {
        pc: 0,
        op: Op::Nop,
        operands: vec![],
    }]
    .into();
    module.functions[0].spans = otter_bytecode::SpanTable::new(&[SpanEntry {
        pc: 0,
        span: (0, 0),
    }]);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let error = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect_err("terminator-less body must fail verification");
    assert!(
        error.to_string().contains("reaches function end"),
        "unexpected admission error: {error}"
    );
}

#[test]
fn unwind_throw_pops_frames_until_handler_or_uncaught() {
    // No handlers anywhere in the stack: the throw escapes as
    // VmError::Uncaught carrying the rendered value.
    let main = Function {
        id: 0,
        name: "<main>".to_string(),
        span: (0, 0),
        locals: 0,
        scratch: 1,
        param_count: 0,
        length: 0,
        scopes: Vec::new(),
        is_strict: false,
        is_arrow: false,
        is_method: false,
        has_rest: false,
        is_async: false,
        is_generator: false,
        is_async_generator: false,
        is_derived_constructor: false,
        is_module: false,
        needs_arguments: false,
        uses_arguments_callee: false,
        arguments_object_kind: ArgumentsObjectKind::Unmapped,
        mapped_argument_bindings: Vec::new(),
        source_text_range: None,
        source_text_span: None,
        module_url: String::new(),
        contains_direct_eval: false,
        primordial_iteration: false,
        ignores_this: false,
        asm_module: false,
        lazy: None,
        preparse: None,
        code: vec![Instruction {
            pc: 0,
            op: Op::ReturnUndefined,
            operands: vec![],
        }]
        .into(),
        spans: otter_bytecode::SpanTable::new(&[SpanEntry {
            pc: 0,
            span: (0, 0),
        }]),
        handlers: Vec::new(),
        number_hint_sites: Vec::new(),
        class_hint_sites: Vec::new(),
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    // One activation per execution turn: the handler-less frame is
    // completed and the throw escapes its floor.
    stack.push(interp.test_frame_for_function(&main).unwrap());
    let context = interp
        .link_module(
            module_with(
                vec![Instruction {
                    pc: 0,
                    op: Op::ReturnUndefined,
                    operands: vec![],
                }],
                1,
            ),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let err = interp
        .unwind_throw(
            &context,
            &mut stack,
            Value::boolean(true),
            crate::activation_stack::ThrowSite::Instruction,
        )
        .unwrap_err();
    match err {
        VmError::Uncaught => assert_eq!(
            interp.error_detail(),
            Some(run_control::ErrorDetail::Uncaught("true".into()))
        ),
        other => panic!("expected Uncaught, got {other:?}"),
    }
    assert!(stack.is_empty(), "frames should be drained on uncaught");
}

#[test]
fn unwind_throw_lands_in_catch_handler() {
    let main = Function {
        id: 0,
        name: "<main>".to_string(),
        span: (0, 0),
        locals: 0,
        scratch: 2,
        param_count: 0,
        length: 0,
        scopes: Vec::new(),
        is_strict: false,
        is_arrow: false,
        is_method: false,
        has_rest: false,
        is_async: false,
        is_generator: false,
        is_async_generator: false,
        is_derived_constructor: false,
        is_module: false,
        needs_arguments: false,
        uses_arguments_callee: false,
        arguments_object_kind: ArgumentsObjectKind::Unmapped,
        mapped_argument_bindings: Vec::new(),
        source_text_range: None,
        source_text_span: None,
        module_url: String::new(),
        contains_direct_eval: false,
        primordial_iteration: false,
        ignores_this: false,
        asm_module: false,
        lazy: None,
        preparse: None,
        code: vec![Instruction {
            pc: 0,
            op: Op::ReturnUndefined,
            operands: vec![],
        }]
        .into(),
        spans: otter_bytecode::SpanTable::new(&[SpanEntry {
            pc: 0,
            span: (0, 0),
        }]),
        handlers: Vec::new(),
        number_hint_sites: Vec::new(),
        class_hint_sites: Vec::new(),
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let frame = interp.test_frame_for_function(&main).unwrap();
    stack.push(frame);
    let mut module = module_with(
        vec![
            Instruction {
                pc: 0,
                op: Op::Throw,
                operands: vec![Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::ReturnUndefined,
                operands: vec![],
            },
            Instruction {
                pc: 2,
                op: Op::Return,
                operands: vec![Operand::Register(1)],
            },
        ],
        2,
    );
    module.functions[0].handlers = vec![otter_bytecode::ExceptionHandler {
        start: 0,
        end: 1,
        target: 2,
        exception: 1,
    }];
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    interp
        .unwind_throw(
            &context,
            &mut stack,
            Value::boolean(true),
            crate::activation_stack::ThrowSite::Instruction,
        )
        .unwrap();
    assert_eq!(stack[0].pc, 2);
    assert_eq!(stack[0].registers.get(1).unwrap(), Value::boolean(true));
}

#[test]
fn is_callable_recognises_call_shapes() {
    assert!(is_callable(&Value::function(7)));
    let mut closure_heap = otter_gc::GcHeap::new().expect("closure heap");
    let closure_handle =
        crate::closure::alloc_closure(&mut closure_heap, 7, Value::undefined(), None, None)
            .expect("closure");
    assert!(is_callable(&Value::closure(closure_handle)));
    let mut heap = crate::object::fixture_heap();
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let bound = crate::test_support::alloc_bound_function(
        &mut interp,
        Value::function(7),
        Value::undefined(),
        ValueWindow::from(&[]),
    )
    .expect("bound");
    assert!(is_callable(&Value::bound_function(bound)));
    assert!(!is_callable(&Value::number(NumberValue::Smi(1))));
    assert!(!is_callable(&Value::object(
        crate::object::alloc_object_old_for_fixture(&mut heap).unwrap()
    )));
}

#[test]
fn native_call_context_receives_method_receiver() {
    fn return_this(ctx: &mut NativeCtx<'_>, _: ValueWindow<'_>) -> Result<Value, NativeError> {
        Ok(ctx.this_value().get())
    }

    let module = module_with(vec![], 1);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let callee =
        native_value_static(interp.gc_heap_mut(), "returnThis", 0, return_this).expect("native");
    let receiver =
        Value::object(crate::object::alloc_object_old_for_fixture(interp.gc_heap_mut()).unwrap());
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    stack.push(
        interp
            .test_frame_for_function(&module.functions[0])
            .unwrap(),
    );
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");

    with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        interp.invoke(stack, &context, &callee, receiver, SmallVec::new(), 0)?;
        crate::test_support::complete_staged_call(interp, stack, &context)
    })
    .unwrap();

    assert_eq!(stack[0].registers.get(0).unwrap(), receiver);
}

#[test]
fn native_construct_context_walks_the_live_caller_stack() {
    fn record_depth(ctx: &mut NativeCtx<'_>, _: ValueWindow<'_>) -> Result<Value, NativeError> {
        let context = ctx
            .execution_context()
            .cloned()
            .ok_or_else(|| NativeError::TypeError {
                name: "recordDepth",
                reason: "missing execution context".to_string(),
            })?;
        let depth = i32::try_from(ctx.capture_active_frames(&context, usize::MAX).len())
            .unwrap_or(i32::MAX);
        let receiver = ctx.this_value().get();
        ctx.set_value_property(receiver, "callerDepth", Value::number_i32(depth))?;
        Ok(Value::undefined())
    }

    let module = module_with(vec![], 2);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let callee = Value::native_function(
        NativeFunction::new_receiver_constructor_static_with_roots(
            interp.gc_heap_mut(),
            "recordDepth",
            0,
            record_depth,
            &mut |_: &mut otter_gc::BodyTracer<'_>| {},
        )
        .expect("native constructor"),
    );
    let mut stack = crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .expect("caller frame");
    frame.registers.set(0, callee).unwrap();
    stack.push(frame);
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let operands = vec![
        Operand::Register(1),
        Operand::Register(0),
        Operand::ConstIndex(0),
    ];

    with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        let staged = interp
            .do_construct(stack, &context, &operands)
            .map_err(crate::CommittedValueError::completed_call);
        complete_staged(interp, stack, &context, staged)
    })
    .expect("native construct");

    let receiver = stack[0]
        .registers
        .get(1)
        .unwrap()
        .as_object()
        .expect("constructor returns its receiver");
    assert_eq!(
        object::get(receiver, interp.gc_heap(), "callerDepth"),
        Some(Value::number_i32(1)),
    );
}

#[test]
fn direct_native_call_uses_contiguous_argument_window() {
    fn sum_smi_args(_: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
        let mut sum = 0;
        for arg in args {
            match arg.as_number().and_then(|n| n.as_smi()) {
                Some(n) => sum += n,
                None => {
                    return Err(NativeError::TypeError {
                        name: "sum",
                        reason: "expected smi".to_string(),
                    });
                }
            }
        }
        Ok(Value::number(NumberValue::Smi(sum)))
    }

    let module = module_with(vec![], 4);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let callee = native_value_static(interp.gc_heap_mut(), "sum", 2, sum_smi_args).expect("native");
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, callee).unwrap();
    frame
        .registers
        .set(1, Value::number(NumberValue::Smi(8)))
        .unwrap();
    frame
        .registers
        .set(2, Value::number(NumberValue::Smi(13)))
        .unwrap();
    stack.push(frame);
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let operands = vec![
        Operand::Register(3),
        Operand::Register(0),
        Operand::ConstIndex(2),
        Operand::Register(1),
        Operand::Register(2),
    ];

    with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        let staged = interp
            .do_call(stack, &context, &operands)
            .map_err(crate::CommittedValueError::completed_call);
        complete_staged(interp, stack, &context, staged)
    })
    .unwrap();

    assert_eq!(
        stack[0].registers.get(3).unwrap(),
        Value::number(NumberValue::Smi(21))
    );
}

#[test]
fn proxy_call_argv_array_uses_young_allocation_with_frame_roots() {
    fn return_argv_array(
        _: &mut NativeCtx<'_>,
        args: ValueWindow<'_>,
    ) -> Result<Value, NativeError> {
        Ok(args.argument(2))
    }

    fn target_noop(_: &mut NativeCtx<'_>, _: ValueWindow<'_>) -> Result<Value, NativeError> {
        Ok(Value::undefined())
    }

    let module = module_with(vec![], 4);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let apply = native_value_static(interp.gc_heap_mut(), "apply", 3, return_argv_array).unwrap();
    let target = native_value_static(interp.gc_heap_mut(), "target", 0, target_noop).unwrap();
    let mut handler = object::alloc_object_old_for_fixture(interp.gc_heap_mut()).unwrap();
    assert!(
        object::define_own_property_in_place(
            &mut handler,
            interp.gc_heap_mut(),
            "apply",
            crate::object::PropertyDescriptor::data(apply, true, true, true)
        )
        .expect("fixture property allocation")
    );
    let proxy = Value::proxy(
        crate::proxy::JsProxy::new(interp.gc_heap_mut(), target, Value::object(handler)).unwrap(),
    );

    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(0, proxy).unwrap();
    frame
        .registers
        .set(1, Value::number(NumberValue::Smi(7)))
        .unwrap();
    frame
        .registers
        .set(2, Value::number(NumberValue::Smi(11)))
        .unwrap();
    stack.push(frame);
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let operands = vec![
        Operand::Register(3),
        Operand::Register(0),
        Operand::ConstIndex(2),
        Operand::Register(1),
        Operand::Register(2),
    ];

    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        let staged = interp
            .do_call(stack, &context, &operands)
            .map_err(crate::CommittedValueError::completed_call);
        complete_staged(interp, stack, &context, staged)
    })
    .unwrap();
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;

    let Some(argv) = (stack[0].registers.get(3).unwrap()).as_array() else {
        panic!("expected proxy apply argv array");
    };
    let elements = array::with_elements(argv, interp.gc_heap(), |elements| elements.to_vec());
    assert_eq!(
        elements,
        vec![
            Value::number(NumberValue::Smi(7)),
            Value::number(NumberValue::Smi(11)),
        ]
    );
    assert!(
        after > before,
        "proxy apply argv array should allocate in young space"
    );
}

#[test]
fn proxy_construct_argv_array_uses_young_allocation_with_frame_roots() {
    fn return_proxy_arg(
        _: &mut NativeCtx<'_>,
        args: ValueWindow<'_>,
    ) -> Result<Value, NativeError> {
        Ok(args.argument(2))
    }

    let ctor = test_function(
        1,
        "Ctor",
        0,
        1,
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadThis,
                operands: vec![Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
    );
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 2, vec![]), ctor],
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let construct =
        native_value_static(interp.gc_heap_mut(), "construct", 3, return_proxy_arg).unwrap();
    let mut handler = object::alloc_object_old_for_fixture(interp.gc_heap_mut()).unwrap();
    assert!(
        object::define_own_property_in_place(
            &mut handler,
            interp.gc_heap_mut(),
            "construct",
            crate::object::PropertyDescriptor::data(construct, true, true, true)
        )
        .expect("fixture property allocation")
    );
    let proxy = Value::proxy(
        crate::proxy::JsProxy::new(
            interp.gc_heap_mut(),
            Value::function(1),
            Value::object(handler),
        )
        .unwrap(),
    );

    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    let mut frame = interp
        .test_frame_for_function(&module.functions[0])
        .unwrap();
    frame.registers.set(1, proxy).unwrap();
    stack.push(frame);
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    let operands = vec![
        Operand::Register(0),
        Operand::Register(1),
        Operand::ConstIndex(0),
    ];

    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        let staged = interp
            .do_construct(stack, &context, &operands)
            .map_err(crate::CommittedValueError::completed_call);
        complete_staged(interp, stack, &context, staged)
    })
    .unwrap();
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;

    assert!(stack[0].registers.get(0).unwrap().is_proxy());
    assert!(
        after > before,
        "proxy construct argv array should allocate in young space"
    );
}

#[test]
fn run_callable_sync_proxy_argv_array_uses_runtime_rooted_young_allocation() {
    fn return_argv_array(
        _: &mut NativeCtx<'_>,
        args: ValueWindow<'_>,
    ) -> Result<Value, NativeError> {
        Ok(args.argument(2))
    }

    fn target_noop(_: &mut NativeCtx<'_>, _: ValueWindow<'_>) -> Result<Value, NativeError> {
        Ok(Value::undefined())
    }

    let module = module_with(Vec::new(), 1);
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let apply = native_value_static(interp.gc_heap_mut(), "apply", 3, return_argv_array).unwrap();
    let target = native_value_static(interp.gc_heap_mut(), "target", 0, target_noop).unwrap();
    let mut handler = object::alloc_object_old_for_fixture(interp.gc_heap_mut()).unwrap();
    assert!(
        object::define_own_property_in_place(
            &mut handler,
            interp.gc_heap_mut(),
            "apply",
            crate::object::PropertyDescriptor::data(apply, true, true, true)
        )
        .expect("fixture property allocation")
    );
    let proxy = Value::proxy(
        crate::proxy::JsProxy::new(interp.gc_heap_mut(), target, Value::object(handler)).unwrap(),
    );
    let args: SmallVec<[Value; 8]> = smallvec::smallvec![
        Value::number(NumberValue::Smi(3)),
        Value::number(NumberValue::Smi(5)),
    ];

    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let result = interp
        .run_callable_sync(&context, &proxy, Value::undefined(), args)
        .unwrap();
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;

    let Some(argv) = (result).as_array() else {
        panic!("proxy apply trap should return the synthesized argv array");
    };
    let elements = array::with_elements(argv, interp.gc_heap(), |elements| elements.to_vec());
    assert_eq!(
        elements,
        vec![
            Value::number(NumberValue::Smi(3)),
            Value::number(NumberValue::Smi(5)),
        ]
    );
    assert!(
        after > before,
        "run_callable_sync proxy argv array should allocate in young space"
    );
}

#[test]
fn rooted_construct_receiver_uses_shared_turn_young_allocation() {
    let ctor = test_function(
        1,
        "Ctor",
        0,
        1,
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadThis,
                operands: vec![Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
    );
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 1, Vec::new()), ctor],
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let mut stack = crate::test_support::FrameChainFixture::new();
    let target = Value::function(1);

    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let result = with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        interp.run_construct_sync_rooted(stack, &context, &target, target, SmallVec::new(), 0)
    })
    .unwrap();
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;

    assert!(result.is_object());
    assert!(
        after > before,
        "rooted construct should allocate the receiver in young space"
    );
}

#[test]
fn rooted_construct_proxy_argv_array_uses_shared_turn_young_allocation() {
    fn return_argv_array(
        _: &mut NativeCtx<'_>,
        args: ValueWindow<'_>,
    ) -> Result<Value, NativeError> {
        Ok(args.argument(1))
    }

    let ctor = test_function(
        1,
        "Ctor",
        0,
        1,
        vec![
            Instruction {
                pc: 0,
                op: Op::LoadThis,
                operands: vec![Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
    );
    let module = BytecodeModule {
        module: "test.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![test_function(0, "<main>", 0, 1, Vec::new()), ctor],
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    let construct =
        native_value_static(interp.gc_heap_mut(), "construct", 3, return_argv_array).unwrap();
    let mut handler = object::alloc_object_old_for_fixture(interp.gc_heap_mut()).unwrap();
    assert!(
        object::define_own_property_in_place(
            &mut handler,
            interp.gc_heap_mut(),
            "construct",
            crate::object::PropertyDescriptor::data(construct, true, true, true)
        )
        .expect("fixture property allocation")
    );
    let proxy = Value::proxy(
        crate::proxy::JsProxy::new(
            interp.gc_heap_mut(),
            Value::function(1),
            Value::object(handler),
        )
        .unwrap(),
    );
    let args: SmallVec<[Value; 8]> = smallvec::smallvec![Value::number(NumberValue::Smi(13))];
    let mut stack = crate::test_support::FrameChainFixture::new();

    let before = interp.gc_heap_mut().stats().new_allocated_bytes;
    let result = with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        interp.run_construct_sync_rooted(stack, &context, &proxy, proxy, args, 0)
    })
    .unwrap();
    let after = interp.gc_heap_mut().stats().new_allocated_bytes;

    let Some(argv) = (result).as_array() else {
        panic!("proxy construct trap should return the synthesized argv array");
    };
    let elements = array::with_elements(argv, interp.gc_heap(), |elements| elements.to_vec());
    assert_eq!(elements, vec![Value::number(NumberValue::Smi(13))]);
    assert!(
        after > before,
        "rooted proxy construct argv array should allocate in young space"
    );
}

#[test]
fn arrow_closure_overrides_call_site_this() {
    // <main>: r0 = LoadThis; Return r0
    // The arrow closure wraps function id 1 with `is_arrow=true`
    // and a `bound_this = Some({tag: "outer"})`. We sneak the
    // bound `this` in by hand-building the closure value rather
    // than going through the full call sequence — the unit test
    // is proving that the arrow's lexical receiver wins, not
    // that the compiler emits the right opcode (the engine
    // suite's `arrow-this.ts` covers the latter).
    let main = Function {
        id: 0,
        name: "<main>".to_string(),
        span: (0, 0),
        locals: 0,
        scratch: 1,
        param_count: 0,
        length: 0,
        scopes: Vec::new(),
        is_strict: false,
        is_arrow: false,
        is_method: false,
        has_rest: false,
        is_async: false,
        is_generator: false,
        is_async_generator: false,
        is_derived_constructor: false,
        is_module: false,
        needs_arguments: false,
        uses_arguments_callee: false,
        arguments_object_kind: ArgumentsObjectKind::Unmapped,
        mapped_argument_bindings: Vec::new(),
        source_text_range: None,
        source_text_span: None,
        module_url: String::new(),
        contains_direct_eval: false,
        primordial_iteration: false,
        ignores_this: false,
        asm_module: false,
        lazy: None,
        preparse: None,
        code: vec![Instruction {
            pc: 0,
            op: Op::ReturnUndefined,
            operands: vec![],
        }]
        .into(),
        spans: otter_bytecode::SpanTable::new(&[SpanEntry {
            pc: 0,
            span: (0, 0),
        }]),
        handlers: Vec::new(),
        number_hint_sites: Vec::new(),
        class_hint_sites: Vec::new(),
    };
    let arrow = Function {
        id: 1,
        name: "<arrow>".to_string(),
        span: (0, 0),
        locals: 0,
        scratch: 1,
        param_count: 0,
        length: 0,
        scopes: Vec::new(),
        is_strict: false,
        is_arrow: true,
        is_method: false,
        has_rest: false,
        is_async: false,
        is_generator: false,
        is_async_generator: false,
        is_derived_constructor: false,
        is_module: false,
        needs_arguments: false,
        uses_arguments_callee: false,
        arguments_object_kind: ArgumentsObjectKind::Unmapped,
        mapped_argument_bindings: Vec::new(),
        source_text_range: None,
        source_text_span: None,
        module_url: String::new(),
        contains_direct_eval: false,
        primordial_iteration: false,
        ignores_this: false,
        asm_module: false,
        lazy: None,
        preparse: None,
        code: vec![
            Instruction {
                pc: 0,
                op: Op::LoadThis,
                operands: vec![Operand::Register(0)],
            },
            Instruction {
                pc: 1,
                op: Op::ReturnValue,
                operands: vec![Operand::Register(0)],
            },
        ]
        .into(),
        spans: otter_bytecode::SpanTable::new(&[SpanEntry {
            pc: 0,
            span: (0, 0),
        }]),
        handlers: Vec::new(),
        number_hint_sites: Vec::new(),
        class_hint_sites: Vec::new(),
    };
    let module = BytecodeModule {
        module: "arrow.ts".to_string(),
        template_sites: Vec::new(),
        source_kind: BcSourceKind::TypeScript,
        functions: vec![main, arrow],
        constants: vec![],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    };
    // Build the closure by hand and dispatch via `invoke`. The
    // bound_this is a marker string — if `LoadThis` returns it,
    // the lexical override is working.
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let bound = JsString::from_str("outer", interp.gc_heap_mut()).unwrap();
    let closure_handle = crate::closure::alloc_closure(
        interp.gc_heap_mut(),
        1,
        Value::undefined(),
        Some(Value::string(bound)),
        None,
    )
    .expect("closure alloc");
    let closure = Value::closure(closure_handle);
    let mut stack: crate::test_support::FrameChainFixture =
        crate::test_support::FrameChainFixture::new();
    stack.push(
        interp
            .test_frame_for_function(&module.functions[0])
            .unwrap(),
    );
    let context = interp
        .link_module(
            module.clone(),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
    // Caller-supplied this is `Null` — the closure must override. The
    // trampoline classifies the arrow and binds its lexical receiver.
    with_test_runtime_turn(&mut interp, &mut stack, |interp, stack| {
        interp.invoke(stack, &context, &closure, Value::null(), SmallVec::new(), 0)?;
        crate::test_support::complete_staged_call(interp, stack, &context)
    })
    .unwrap();
    assert_eq!(stack[0].registers.get(0).unwrap(), Value::string(bound));
}

#[test]
fn interrupt_handle_breaks_loop() {
    let module = module_with(
        vec![
            Instruction {
                pc: 0,
                op: Op::Nop,
                operands: vec![],
            },
            Instruction {
                pc: 1,
                op: Op::Return,
                operands: vec![Operand::Register(0)],
            },
        ],
        1,
    );
    let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
    let handle = interp.interrupt_handle();
    handle.interrupt();
    let context = interp
        .link_module(module, crate::source_registry::SourceRegistry::default())
        .expect("valid bytecode fixture");
    assert_eq!(
        interp.run(&context).unwrap_err().error,
        VmError::Interrupted
    );
}

#[test]
fn dense_arith_feedback_accumulates_in_the_owning_code_block() {
    let seed = jit::JitCompileSnapshot::without_feedback(
        5,
        0,
        4,
        vec![0u32, 16, 32]
            .into_iter()
            .map(|byte_pc| {
                jit::JitTestInstruction::new(
                    Op::Add,
                    byte_pc / 16,
                    byte_pc,
                    vec![
                        Operand::Register(0),
                        Operand::Register(1),
                        Operand::Register(2),
                    ],
                )
            })
            .collect(),
    );
    let code_block = seed.code_block;
    let int_site = code_block.feedback_at(0).unwrap();
    int_site.record_arith(Value::number_i32(1), Value::number_i32(2));
    int_site.record_arith(Value::number_i32(7), Value::number_i32(-3));
    let num_site = code_block.feedback_at(1).unwrap();
    num_site.record_arith(Value::number_i32(1), Value::number_f64(2.5));
    assert!(code_block.feedback_at(2).unwrap().widen_arith_to_float());

    assert_eq!(
        code_block.feedback_at(0).unwrap().arith_bits(),
        jit_feedback::ARITH_INT32
    );
    assert_eq!(
        code_block.feedback_at(1).unwrap().arith_bits(),
        jit_feedback::ARITH_INT32 | jit_feedback::ARITH_FLOAT64
    );
    assert_eq!(
        code_block.feedback_at(2).unwrap().arith_bits(),
        jit_feedback::ARITH_INT32 | jit_feedback::ARITH_FLOAT64
    );

    let other = jit::JitCompileSnapshot::without_feedback(
        9,
        0,
        1,
        vec![jit::JitTestInstruction::new(
            Op::Add,
            0,
            0,
            vec![
                Operand::Register(0),
                Operand::Register(0),
                Operand::Register(0),
            ],
        )],
    );
    assert_eq!(other.code_block.feedback_at(0).unwrap().arith_bits(), 0);
}

#[test]
fn snapshot_restore_republishes_owned_interpreter_destinations() {
    let mut vm = Interpreter::new().expect("fixture interpreter bootstrap");
    let context = vm
        .link_module(
            module_with(
                vec![Instruction {
                    pc: 0,
                    op: Op::ReturnUndefined,
                    operands: vec![],
                }],
                3,
            ),
            crate::source_registry::SourceRegistry::default(),
        )
        .unwrap();
    let donor = crate::interp::jit_bake_env::BakeEnv::capture(&vm)
        .current_direct_callee_plan(context.exec_function(0).unwrap())
        .unwrap();
    let snapshot = vm.capture_isolate_snapshot().unwrap();
    let restored =
        Interpreter::from_isolate_snapshot(&snapshot, &otter_resource::ResourceAccount::default())
            .unwrap();
    let restored_context = restored.function_context(None, 0).unwrap();
    let function = restored_context.exec_function(0).unwrap();
    let plan = crate::interp::jit_bake_env::BakeEnv::capture(&restored)
        .current_direct_callee_plan(function)
        .unwrap();
    assert_eq!(plan.function_id, function.id);
    assert_eq!(plan.tier, native_abi::NativeFrameKind::Interpreter);
    assert_eq!(plan.code_object_id, 0);
    assert_ne!(plan.entry_cell, donor.entry_cell);
    // SAFETY: restoration owns fresh permanent function and entry cells.
    let cell = unsafe { &*(plan.entry_cell as *const native_abi::FunctionEntryCell) };
    assert_eq!(cell.register_count, function.register_count);
    assert_eq!(cell.param_count, function.param_count);
    assert_ne!(cell.current_generation(), 0);
}
