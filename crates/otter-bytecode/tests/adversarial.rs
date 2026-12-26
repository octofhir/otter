//! Adversarial admission corpus for the mandatory bytecode verifier.
//!
//! Every artifact reaching [`decode_module`] is untrusted. This suite drives a
//! seed corpus through byte-level and structural mutation and asserts the two
//! properties the admission boundary owes its callers: it never panics, and it
//! never hands back a carrier that its own verifier would reject.
//!
//! # Contents
//! - [`seed_corpus`] — modules spanning the opcode families with distinct
//!   verification domains: control flow, closures, constants, metadata,
//!   variadic call and construct sites, the iteration protocol, suspension
//!   points, classes and private names, module linkage, and context chains
//!   with their scope descriptors, eval lookups, and packed coordinates.
//! - Byte mutations — single- and two-byte flips, truncation, insertion, and
//!   tampering with the leading counts a decoder sizes allocations from.
//! - Structural mutations — decoded fields moved out of their legal domain,
//!   which must produce a typed rejection rather than an admitted module.
//! - Cost bounds — the analyses that are not linear in artifact size stay
//!   inside their declared budget.
//!
//! # Invariants
//! - A mutation may change WHICH error is reported; it may never turn a
//!   rejection into a panic or into an unverified admission.
//! - Seeds themselves must be admitted, or the corpus is testing nothing.

use otter_bytecode::binary::{ModuleDecodeError, decode_module, encode_module};
use otter_bytecode::wordcode::FunctionCodeBuilder;
use otter_bytecode::{
    ArgumentBindingStorage, ArgumentsObjectKind, BindingStoreFallback, BytecodeModule,
    ClassHintSite, Constant, ContextCoord, ExceptionHandler, Function, LookupGlobalMode,
    LookupRefTarget, MappedArgumentBinding, ModuleInit, ModuleResolution, Op, Operand,
    ScopeDescriptor, ScopeFlags, ScopeKind, SlotDescriptor, SlotKind, SourceKind, SpanEntry,
    StoreRefMode, TemplateSite,
};

/// Deterministic 64-bit xorshift. The corpus must reproduce byte for byte
/// across runs and machines, so it never draws on a seeded system RNG.
struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next() % bound as u64).expect("bound fits usize")
    }
}

/// A module with one trivial function — the smallest artifact that still
/// exercises the header, the function table, and the wordcode layout.
fn seed_minimal() -> BytecodeModule {
    let mut code = FunctionCodeBuilder::new();
    code.push(Op::LoadUndefined, &[Operand::Register(0)]);
    code.push(Op::Return, &[Operand::Register(0)]);
    BytecodeModule {
        module: "file:///minimal.js".to_string(),
        template_sites: Vec::new(),
        source_kind: SourceKind::JavaScript,
        functions: vec![Function {
            id: 0,
            name: "<main>".to_string(),
            locals: 1,
            code: code.finish(),
            module_url: "file:///minimal.js".to_string(),
            ..Default::default()
        }],
        function_source: None,
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
    }
}

/// Nested handler ranges, so table structure and handler reachability run.
fn seed_handlers() -> BytecodeModule {
    let mut code = FunctionCodeBuilder::new();
    code.push(Op::LoadUndefined, &[Operand::Register(0)]);
    let skip_inner = code.push(Op::Jump, &[Operand::Imm32(0)]);
    let inner_handler = code.next_pc();
    code.push(Op::LoadUndefined, &[Operand::Register(1)]);
    let after_inner = code.next_pc();
    let skip_outer = code.push(Op::Jump, &[Operand::Imm32(0)]);
    let outer_handler = code.next_pc();
    code.push(Op::LoadUndefined, &[Operand::Register(0)]);
    let end = code.next_pc();
    code.push(Op::ReturnUndefined, &[]);
    set_offset(&mut code, skip_inner, 0, after_inner);
    set_offset(&mut code, skip_outer, 0, end);

    BytecodeModule {
        module: "file:///handlers.js".to_string(),
        template_sites: Vec::new(),
        source_kind: SourceKind::JavaScript,
        functions: vec![Function {
            id: 0,
            name: "<main>".to_string(),
            locals: 2,
            code: code.finish(),
            handlers: vec![
                ExceptionHandler {
                    start: 0,
                    end: inner_handler,
                    target: inner_handler,
                    exception: 1,
                },
                ExceptionHandler {
                    start: 0,
                    end: outer_handler,
                    target: outer_handler,
                    exception: 0,
                },
            ],
            module_url: "file:///handlers.js".to_string(),
            ..Default::default()
        }],
        function_source: None,
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
    }
}

/// Two functions, a closure-context read, a populated constant pool, a
/// template site, and source metadata — the index-bearing domains.
fn seed_rich() -> BytecodeModule {
    let mut inner = FunctionCodeBuilder::new();
    inner.push(Op::LoadClosureContext, &[Operand::Register(0)]);
    inner.push(
        Op::LoadContextSlot,
        &[
            Operand::Register(0),
            Operand::Register(0),
            Operand::Imm32(coord(0, 0)),
        ],
    );
    inner.push(Op::Return, &[Operand::Register(0)]);

    let mut outer = FunctionCodeBuilder::new();
    outer.push(
        Op::LoadString,
        &[Operand::Register(0), Operand::ConstIndex(0)],
    );
    outer.push(
        Op::LoadNumber,
        &[Operand::Register(1), Operand::ConstIndex(1)],
    );
    outer.push(
        Op::GetTemplateObject,
        &[Operand::Register(2), Operand::ConstIndex(0)],
    );
    outer.push(Op::Return, &[Operand::Register(0)]);

    BytecodeModule {
        module: "file:///rich.js".to_string(),
        template_sites: vec![TemplateSite {
            cooked: vec![Some(vec![0x61, 0xd800, 0xfffd, 0xdc00]), None],
            raw: vec!["a".to_string(), "\\u{}".to_string()],
        }],
        source_kind: SourceKind::TypeScript,
        functions: vec![
            Function {
                id: 0,
                name: "<main>".to_string(),
                locals: 3,
                code: outer.finish(),
                module_url: "file:///rich.js".to_string(),
                spans: otter_bytecode::SpanTable::new(&[SpanEntry {
                    pc: 0,
                    span: (0, 4),
                }]),
                number_hint_sites: vec![1],
                class_hint_sites: vec![ClassHintSite {
                    pc: 3,
                    class_function_id: 1,
                }],
                ..Default::default()
            },
            Function {
                id: 1,
                name: "inner".to_string(),
                locals: 1,
                is_strict: true,
                arguments_object_kind: ArgumentsObjectKind::Unmapped,
                code: inner.finish(),
                module_url: "file:///rich.js".to_string(),
                ..Default::default()
            },
        ],
        function_source: Some("function main() {}".to_string()),
        constants: vec![
            Constant::String {
                utf16: vec![0xD83D, 0xDE00].into(),
            },
            Constant::Number {
                bits: f64::NAN.to_bits(),
            },
        ],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
    }
}

/// Call, construct, and closure-construction sites: the variadic operand
/// shapes whose argument count rides in the instruction, and the two opcodes
/// that name another function in the module table.
fn seed_calls() -> BytecodeModule {
    let mut callee = FunctionCodeBuilder::new();
    callee.push(Op::LoadUndefined, &[Operand::Register(0)]);
    callee.push(Op::Return, &[Operand::Register(0)]);

    let mut captured = FunctionCodeBuilder::new();
    captured.push(Op::LoadClosureContext, &[Operand::Register(0)]);
    captured.push(
        Op::LoadContextSlotChecked,
        &[
            Operand::Register(0),
            Operand::Register(0),
            Operand::Imm32(coord(0, 0)),
        ],
    );
    captured.push(Op::Return, &[Operand::Register(0)]);

    let mut tail = FunctionCodeBuilder::new();
    tail.push(Op::LoadUndefined, &[Operand::Register(0)]);
    tail.push(
        Op::TailCall,
        &[
            Operand::Register(1),
            Operand::Register(0),
            Operand::ConstIndex(1),
            Operand::Register(0),
        ],
    );
    tail.push(Op::ReturnUndefined, &[]);

    let mut main = FunctionCodeBuilder::new();
    main.push(Op::LoadUndefined, &[Operand::Register(4)]);
    main.push(
        Op::CreateContext,
        &[
            Operand::Register(4),
            Operand::Register(4),
            Operand::Imm32(0),
        ],
    );
    main.push(
        Op::MakeFunction,
        &[Operand::Register(0), Operand::ConstIndex(0)],
    );
    main.push(
        Op::MakeClosure,
        &[
            Operand::Register(1),
            Operand::ConstIndex(1),
            Operand::Register(4),
        ],
    );
    main.push(Op::NewObject, &[Operand::Register(2)]);
    main.push(
        Op::Call,
        &[
            Operand::Register(3),
            Operand::Register(0),
            Operand::ConstIndex(1),
            Operand::Register(2),
        ],
    );
    main.push(
        Op::CallWithThis,
        &[
            Operand::Register(3),
            Operand::Register(0),
            Operand::Register(2),
            Operand::ConstIndex(1),
            Operand::Register(2),
        ],
    );
    main.push(
        Op::CallMethodValue,
        &[
            Operand::Register(3),
            Operand::Register(2),
            Operand::ConstIndex(2),
            Operand::ConstIndex(1),
            Operand::Register(2),
        ],
    );
    main.push(
        Op::New,
        &[
            Operand::Register(3),
            Operand::Register(0),
            Operand::ConstIndex(0),
        ],
    );
    main.push(
        Op::CallSpread,
        &[
            Operand::Register(3),
            Operand::Register(0),
            Operand::Register(2),
            Operand::Register(2),
        ],
    );
    main.push(
        Op::NewSpread,
        &[
            Operand::Register(3),
            Operand::Register(0),
            Operand::Register(2),
        ],
    );
    main.push(Op::Return, &[Operand::Register(3)]);

    BytecodeModule {
        module: "file:///calls.js".to_string(),
        template_sites: Vec::new(),
        source_kind: SourceKind::JavaScript,
        functions: vec![
            Function {
                id: 0,
                name: "<main>".to_string(),
                locals: 5,
                scopes: vec![scope(ScopeKind::Block, &[("x", SlotKind::Let)])],
                code: main.finish(),
                module_url: "file:///calls.js".to_string(),
                ..Default::default()
            },
            Function {
                id: 1,
                name: "callee".to_string(),
                locals: 1,
                param_count: 1,
                length: 1,
                code: callee.finish(),
                module_url: "file:///calls.js".to_string(),
                ..Default::default()
            },
            Function {
                id: 2,
                name: "captured".to_string(),
                locals: 1,
                code: captured.finish(),
                module_url: "file:///calls.js".to_string(),
                ..Default::default()
            },
            Function {
                id: 3,
                name: "tail".to_string(),
                locals: 2,
                code: tail.finish(),
                module_url: "file:///calls.js".to_string(),
                ..Default::default()
            },
        ],
        function_source: None,
        constants: vec![
            Constant::FunctionId { index: 1 },
            Constant::FunctionId { index: 2 },
            Constant::String {
                utf16: "method".encode_utf16().collect(),
            },
        ],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
    }
}

/// The iteration protocol: a `for…of` spine plus the close sequence and the
/// async-iterator entry points, driven around a back edge so the control-flow
/// analysis sees a loop rather than a straight line.
fn seed_iterators() -> BytecodeModule {
    let mut code = FunctionCodeBuilder::new();
    code.push(Op::NewObject, &[Operand::Register(0)]);
    code.push(
        Op::GetIterator,
        &[Operand::Register(1), Operand::Register(0)],
    );
    let head = code.next_pc();
    code.push(
        Op::IteratorNext,
        &[
            Operand::Register(2),
            Operand::Register(3),
            Operand::Register(1),
        ],
    );
    code.push(Op::CheckIteratorResult, &[Operand::Register(2)]);
    let exit = code.push(Op::JumpIfTrue, &[Operand::Imm32(0), Operand::Register(3)]);
    let back = code.push(Op::Jump, &[Operand::Imm32(0)]);
    let after = code.next_pc();
    code.push(
        Op::IteratorClose,
        &[Operand::Register(1), Operand::Imm32(0)],
    );
    code.push(
        Op::IteratorClose,
        &[Operand::Register(1), Operand::Imm32(1)],
    );
    code.push(
        Op::GetAsyncIterator,
        &[Operand::Register(4), Operand::Register(0)],
    );
    code.push(
        Op::AsyncIteratorReturn,
        &[
            Operand::Register(5),
            Operand::Register(6),
            Operand::Register(4),
        ],
    );
    code.push(Op::ForInKeys, &[Operand::Register(7), Operand::Register(0)]);
    code.push(Op::Return, &[Operand::Register(2)]);
    set_offset(&mut code, exit, 0, after);
    set_offset(&mut code, back, 0, head);

    BytecodeModule {
        module: "file:///iterators.js".to_string(),
        template_sites: Vec::new(),
        source_kind: SourceKind::JavaScript,
        functions: vec![Function {
            id: 0,
            name: "<main>".to_string(),
            locals: 8,
            code: code.finish(),
            module_url: "file:///iterators.js".to_string(),
            ..Default::default()
        }],
        function_source: None,
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
    }
}

/// Suspension points. Generator, async, and async-generator bodies carry the
/// opcodes whose successor shape is a resumption rather than a plain
/// fallthrough, and the flags that decide how a frame parks.
fn seed_suspensions() -> BytecodeModule {
    let mut generator = FunctionCodeBuilder::new();
    generator.push(Op::GeneratorStart, &[]);
    generator.push(Op::LoadUndefined, &[Operand::Register(0)]);
    generator.push(
        Op::Yield,
        &[
            Operand::Register(1),
            Operand::Register(2),
            Operand::Register(0),
        ],
    );
    generator.push(
        Op::YieldDelegate,
        &[
            Operand::Register(1),
            Operand::Register(2),
            Operand::Register(0),
        ],
    );
    generator.push(Op::ReturnUndefined, &[]);

    let mut asynchronous = FunctionCodeBuilder::new();
    asynchronous.push(Op::LoadUndefined, &[Operand::Register(0)]);
    asynchronous.push(Op::Await, &[Operand::Register(1), Operand::Register(0)]);
    asynchronous.push(Op::Return, &[Operand::Register(1)]);

    let mut async_generator = FunctionCodeBuilder::new();
    async_generator.push(Op::GeneratorStart, &[]);
    async_generator.push(Op::LoadUndefined, &[Operand::Register(0)]);
    async_generator.push(Op::Await, &[Operand::Register(1), Operand::Register(0)]);
    async_generator.push(
        Op::Yield,
        &[
            Operand::Register(2),
            Operand::Register(0),
            Operand::Register(1),
        ],
    );
    async_generator.push(Op::ReturnUndefined, &[]);

    let mut main = FunctionCodeBuilder::new();
    main.push(
        Op::MakeFunction,
        &[Operand::Register(0), Operand::ConstIndex(0)],
    );
    main.push(
        Op::MakeFunction,
        &[Operand::Register(1), Operand::ConstIndex(1)],
    );
    main.push(
        Op::MakeFunction,
        &[Operand::Register(2), Operand::ConstIndex(2)],
    );
    main.push(
        Op::Call,
        &[
            Operand::Register(3),
            Operand::Register(0),
            Operand::ConstIndex(0),
        ],
    );
    main.push(Op::Return, &[Operand::Register(3)]);

    BytecodeModule {
        module: "file:///suspensions.js".to_string(),
        template_sites: Vec::new(),
        source_kind: SourceKind::JavaScript,
        functions: vec![
            Function {
                id: 0,
                name: "<main>".to_string(),
                locals: 4,
                code: main.finish(),
                module_url: "file:///suspensions.js".to_string(),
                ..Default::default()
            },
            Function {
                id: 1,
                name: "gen".to_string(),
                locals: 3,
                is_generator: true,
                code: generator.finish(),
                module_url: "file:///suspensions.js".to_string(),
                ..Default::default()
            },
            Function {
                id: 2,
                name: "asyncFn".to_string(),
                locals: 2,
                is_async: true,
                code: asynchronous.finish(),
                module_url: "file:///suspensions.js".to_string(),
                ..Default::default()
            },
            Function {
                id: 3,
                name: "asyncGen".to_string(),
                locals: 3,
                is_async: true,
                is_generator: true,
                is_async_generator: true,
                code: async_generator.finish(),
                module_url: "file:///suspensions.js".to_string(),
                ..Default::default()
            },
        ],
        function_source: None,
        constants: vec![
            Constant::FunctionId { index: 1 },
            Constant::FunctionId { index: 2 },
            Constant::FunctionId { index: 3 },
        ],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
    }
}

/// Class construction, private names, and the `super` accessors — the
/// opcodes whose operands mix a private-name register, a class body, and a
/// derived constructor's deferred `this` binding.
fn seed_classes() -> BytecodeModule {
    let mut constructor = FunctionCodeBuilder::new();
    constructor.push(Op::LoadUndefined, &[Operand::Register(0)]);
    constructor.push(
        Op::SuperConstruct,
        &[
            Operand::Register(1),
            Operand::Register(0),
            Operand::ConstIndex(0),
        ],
    );
    constructor.push(Op::BindThisValue, &[Operand::Register(1)]);
    constructor.push(
        Op::LoadSuperProperty,
        &[
            Operand::Register(2),
            Operand::Register(1),
            Operand::ConstIndex(0),
        ],
    );
    constructor.push(
        Op::SetSuperProperty,
        &[
            Operand::Register(1),
            Operand::ConstIndex(0),
            Operand::Register(2),
        ],
    );
    constructor.push(
        Op::LoadSuperElement,
        &[
            Operand::Register(3),
            Operand::Register(1),
            Operand::Register(2),
        ],
    );
    constructor.push(
        Op::SetSuperElement,
        &[
            Operand::Register(1),
            Operand::Register(2),
            Operand::Register(3),
        ],
    );
    constructor.push(
        Op::SuperConstructSpread,
        &[
            Operand::Register(4),
            Operand::Register(0),
            Operand::Register(0),
        ],
    );
    constructor.push(
        Op::CreateContext,
        &[
            Operand::Register(4),
            Operand::Register(4),
            Operand::Imm32(0),
        ],
    );
    constructor.push(
        Op::ReturnDerived,
        &[
            Operand::Register(0),
            Operand::Register(4),
            Operand::Imm32(ContextCoord::new(0, 0).expect("coord").to_imm32()),
        ],
    );

    let mut method = FunctionCodeBuilder::new();
    method.push(Op::LoadThis, &[Operand::Register(0)]);
    method.push(Op::Return, &[Operand::Register(0)]);

    let mut main = FunctionCodeBuilder::new();
    main.push(
        Op::NewPrivateName,
        &[Operand::Register(0), Operand::ConstIndex(0)],
    );
    main.push(Op::NewObject, &[Operand::Register(1)]);
    main.push(
        Op::MakeFunction,
        &[Operand::Register(2), Operand::ConstIndex(1)],
    );
    main.push(
        Op::MakeFunction,
        &[Operand::Register(3), Operand::ConstIndex(2)],
    );
    main.push(
        Op::MakeClass,
        &[
            Operand::Register(4),
            Operand::Register(2),
            Operand::Register(3),
            Operand::Register(1),
            Operand::Register(1),
        ],
    );
    main.push(Op::ClassCheck, &[Operand::Imm32(0), Operand::Register(4)]);
    main.push(
        Op::PrivateSet,
        &[
            Operand::Register(1),
            Operand::Register(0),
            Operand::Register(4),
        ],
    );
    main.push(
        Op::PrivateGet,
        &[
            Operand::Register(5),
            Operand::Register(1),
            Operand::Register(0),
        ],
    );
    main.push(
        Op::PrivateBrandCheck,
        &[Operand::Register(1), Operand::Register(0)],
    );
    main.push(
        Op::SetFunctionName,
        &[
            Operand::Register(2),
            Operand::Register(1),
            Operand::ConstIndex(0),
        ],
    );
    main.push(
        Op::DefineDataProperty,
        &[
            Operand::Register(1),
            Operand::Register(0),
            Operand::Register(5),
        ],
    );
    main.push(Op::Return, &[Operand::Register(5)]);

    BytecodeModule {
        module: "file:///classes.js".to_string(),
        template_sites: Vec::new(),
        source_kind: SourceKind::JavaScript,
        functions: vec![
            Function {
                id: 0,
                name: "<main>".to_string(),
                locals: 6,
                code: main.finish(),
                module_url: "file:///classes.js".to_string(),
                ..Default::default()
            },
            Function {
                id: 1,
                name: "C".to_string(),
                locals: 5,
                is_strict: true,
                is_derived_constructor: true,
                scopes: vec![ScopeDescriptor {
                    kind: ScopeKind::Params,
                    flags: ScopeFlags {
                        strict: true,
                        ..ScopeFlags::default()
                    },
                    slots: vec![SlotDescriptor {
                        name: ".this".to_string(),
                        kind: SlotKind::DerivedThis,
                        exported: false,
                    }],
                }],
                code: constructor.finish(),
                module_url: "file:///classes.js".to_string(),
                ..Default::default()
            },
            Function {
                id: 2,
                name: "m".to_string(),
                locals: 1,
                is_strict: true,
                is_method: true,
                code: method.finish(),
                module_url: "file:///classes.js".to_string(),
                ..Default::default()
            },
        ],
        function_source: None,
        constants: vec![
            Constant::String {
                utf16: "#field".encode_utf16().collect(),
            },
            Constant::FunctionId { index: 1 },
            Constant::FunctionId { index: 2 },
        ],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
    }
}

/// Module linkage: the instruction family that names another module by URL,
/// plus the linker tables (`module_resolutions`, `module_inits`) whose
/// function ids are a verification domain of their own.
fn seed_modules() -> BytecodeModule {
    let mut module_init = FunctionCodeBuilder::new();
    module_init.push(Op::LoadUndefined, &[Operand::Register(0)]);
    module_init.push(Op::ReturnUndefined, &[]);

    let mut entry = FunctionCodeBuilder::new();
    entry.push(
        Op::EvaluateModule,
        &[Operand::Register(0), Operand::ConstIndex(0)],
    );
    entry.push(Op::MarkModuleEvaluated, &[Operand::ConstIndex(0)]);
    entry.push(
        Op::ImportNamespace,
        &[
            Operand::Register(1),
            Operand::ConstIndex(0),
            Operand::Imm32(0),
        ],
    );
    entry.push(
        Op::ImportNamespace,
        &[
            Operand::Register(2),
            Operand::ConstIndex(0),
            Operand::Imm32(1),
        ],
    );
    entry.push(
        Op::ImportNamespace,
        &[
            Operand::Register(3),
            Operand::ConstIndex(0),
            Operand::Imm32(2),
        ],
    );
    entry.push(
        Op::LoadImportBinding,
        &[
            Operand::Register(4),
            Operand::ConstIndex(0),
            Operand::ConstIndex(1),
        ],
    );
    entry.push(Op::NewObject, &[Operand::Register(5)]);
    entry.push(
        Op::ImportNamespaceDynamic,
        &[
            Operand::Register(6),
            Operand::Register(5),
            Operand::Register(5),
        ],
    );
    entry.push(
        Op::ImportMetaResolve,
        &[Operand::Register(7), Operand::Register(5)],
    );
    entry.push(
        Op::StarReexport,
        &[Operand::Register(5), Operand::Register(3)],
    );
    entry.push(Op::Return, &[Operand::Register(4)]);

    BytecodeModule {
        module: "file:///entry.js".to_string(),
        template_sites: Vec::new(),
        source_kind: SourceKind::JavaScript,
        functions: vec![
            Function {
                id: 0,
                name: "<entry>".to_string(),
                locals: 8,
                code: entry.finish(),
                module_url: "file:///entry.js".to_string(),
                ..Default::default()
            },
            Function {
                id: 1,
                name: "<module-init>".to_string(),
                locals: 1,
                param_count: 2,
                is_module: true,
                is_strict: true,
                code: module_init.finish(),
                module_url: "file:///dep.js".to_string(),
                ..Default::default()
            },
        ],
        function_source: None,
        constants: vec![
            Constant::String {
                utf16: "file:///dep.js".encode_utf16().collect(),
            },
            Constant::String {
                utf16: "name".encode_utf16().collect(),
            },
        ],
        module_resolutions: vec![
            ModuleResolution {
                referrer: "file:///entry.js".to_string(),
                specifier: "./dep.js".to_string(),
                attr_type: None,
                target: "file:///dep.js".to_string(),
                deferred: false,
                dynamic: false,
                synthetic: false,
            },
            ModuleResolution {
                referrer: "file:///entry.js".to_string(),
                specifier: "./dep.js".to_string(),
                attr_type: Some("json".to_string()),
                target: "file:///dep.js".to_string(),
                deferred: true,
                dynamic: true,
                synthetic: true,
            },
        ],
        module_inits: vec![ModuleInit {
            url: "file:///dep.js".to_string(),
            function_id: 1,
        }],
        lazy_environments: Vec::new(),
    }
}

/// Packed context coordinate for a seed.
fn coord(depth: u16, slot: u16) -> i32 {
    ContextCoord::new(depth, slot)
        .expect("seed slot is addressable")
        .to_imm32()
}

/// One scope descriptor with default flags.
fn scope(kind: ScopeKind, slots: &[(&str, SlotKind)]) -> ScopeDescriptor {
    ScopeDescriptor {
        kind,
        flags: ScopeFlags::default(),
        slots: slots
            .iter()
            .map(|(name, kind)| SlotDescriptor {
                name: (*name).to_string(),
                kind: *kind,
                exported: false,
            })
            .collect(),
    }
}

/// Context chains end to end: a sloppy function with an eval-extension
/// anchor, a mapped formal held in its parameter context, a per-iteration
/// copy, every eval-lookup form with its packed immediate, direct eval, a
/// forwarded `arguments`, a closure over the chain, and a derived
/// constructor whose `this` lives in a context slot.
fn seed_contexts() -> BytecodeModule {
    let r = Operand::Register;
    let k = Operand::ConstIndex;
    let imm = Operand::Imm32;

    let mut main = FunctionCodeBuilder::new();
    main.push(Op::LoadClosureContext, &[r(1)]);
    main.push(Op::CreateContext, &[r(2), r(1), imm(0)]);
    main.push(Op::StoreContextSlot, &[r(0), r(2), imm(coord(0, 0))]);
    main.push(Op::CreateContext, &[r(3), r(2), imm(1)]);
    main.push(Op::CopyContext, &[r(3), r(3)]);
    main.push(Op::LoadContextSlotChecked, &[r(4), r(3), imm(coord(0, 0))]);
    main.push(Op::StoreContextSlotChecked, &[r(4), r(3), imm(coord(0, 0))]);
    main.push(Op::LoadLookupSlot, &[r(4), r(3), k(0), imm(coord(1, 0))]);
    main.push(
        Op::StoreLookupSlot,
        &[
            r(4),
            r(3),
            k(0),
            imm(coord(1, 0)),
            imm(BindingStoreFallback::Mutable.to_imm32()),
        ],
    );
    main.push(Op::DeleteLookupSlot, &[r(5), r(3), k(0), imm(1)]);
    main.push(Op::LoadLookupGlobal, &[r(5), r(3), k(1), imm(2)]);
    main.push(Op::TypeofLookupGlobal, &[r(5), r(3), k(1), imm(2)]);
    main.push(
        Op::StoreLookupGlobal,
        &[
            r(5),
            r(3),
            k(1),
            imm(LookupGlobalMode {
                depth: 2,
                strict: false,
            }
            .to_imm32()),
        ],
    );
    main.push(Op::DeleteLookupGlobal, &[r(5), r(3), k(1), imm(2)]);
    main.push(
        Op::ResolveLookupRef,
        &[
            r(6),
            r(3),
            k(0),
            imm(LookupRefTarget::Slot(ContextCoord { depth: 1, slot: 0 }).to_imm32()),
        ],
    );
    main.push(
        Op::StoreRef,
        &[
            r(4),
            r(6),
            k(0),
            imm(StoreRefMode {
                slot: Some(0),
                fallback: BindingStoreFallback::Mutable,
                strict: false,
            }
            .to_imm32()),
        ],
    );
    main.push(Op::DeclareEvalVar, &[r(3), k(1), imm(1)]);
    main.push(Op::StoreVarScope, &[r(4), r(3), k(1), imm(1)]);
    main.push(Op::Eval, &[r(7), r(4), r(3), imm(0)]);
    main.push(Op::CallForwardArguments, &[r(7), r(5), r(5), r(5), r(2)]);
    main.push(Op::MakeClosure, &[r(7), k(2), r(3)]);
    main.push(Op::Return, &[r(7)]);

    let mut constructor = FunctionCodeBuilder::new();
    constructor.push(Op::LoadClosureContext, &[r(0)]);
    constructor.push(Op::CreateContext, &[r(1), r(0), imm(0)]);
    constructor.push(Op::LoadUndefined, &[r(2)]);
    constructor.push(Op::SuperConstruct, &[r(2), r(2), k(0)]);
    constructor.push(Op::BindThisContextSlot, &[r(2), r(1), imm(coord(0, 0))]);
    constructor.push(Op::LoadSelf, &[r(0)]);
    constructor.push(Op::ReturnDerived, &[r(0), r(1), imm(coord(0, 0))]);

    let mut inner = FunctionCodeBuilder::new();
    inner.push(Op::LoadClosureContext, &[r(0)]);
    inner.push(Op::LoadContextSlot, &[r(0), r(0), imm(coord(0, 0))]);
    inner.push(Op::Return, &[r(0)]);

    let mut params = scope(
        ScopeKind::Params,
        &[
            ("a", SlotKind::Param { checked: false }),
            ("arguments", SlotKind::Arguments),
        ],
    );
    params.flags = ScopeFlags {
        strict: false,
        var_scope: true,
        has_extension: true,
    };

    BytecodeModule {
        module: "file:///contexts.js".to_string(),
        template_sites: Vec::new(),
        source_kind: SourceKind::JavaScript,
        functions: vec![
            Function {
                id: 0,
                name: "<main>".to_string(),
                param_count: 1,
                length: 1,
                locals: 8,
                needs_arguments: true,
                contains_direct_eval: true,
                arguments_object_kind: ArgumentsObjectKind::Mapped,
                mapped_argument_bindings: vec![MappedArgumentBinding {
                    argument_index: 0,
                    formal_name: "a".to_string(),
                    storage: ArgumentBindingStorage::Context { reg: 2, slot: 0 },
                }],
                scopes: vec![params, scope(ScopeKind::ForHead, &[("i", SlotKind::Let)])],
                code: main.finish(),
                module_url: "file:///contexts.js".to_string(),
                ..Default::default()
            },
            Function {
                id: 1,
                name: "C".to_string(),
                locals: 3,
                is_strict: true,
                is_derived_constructor: true,
                scopes: vec![ScopeDescriptor {
                    kind: ScopeKind::Params,
                    flags: ScopeFlags {
                        strict: true,
                        ..ScopeFlags::default()
                    },
                    slots: vec![SlotDescriptor {
                        name: ".this".to_string(),
                        kind: SlotKind::DerivedThis,
                        exported: false,
                    }],
                }],
                code: constructor.finish(),
                module_url: "file:///contexts.js".to_string(),
                ..Default::default()
            },
            Function {
                id: 2,
                name: "inner".to_string(),
                locals: 1,
                code: inner.finish(),
                module_url: "file:///contexts.js".to_string(),
                ..Default::default()
            },
        ],
        function_source: None,
        constants: vec![
            Constant::String {
                utf16: "a".encode_utf16().collect(),
            },
            Constant::String {
                utf16: "g".encode_utf16().collect(),
            },
            Constant::FunctionId { index: 2 },
        ],
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
    }
}

/// Rewrite one control-flow operand so it lands on `target`.
///
/// Wordcode targets are relative to the instruction AFTER the one carrying
/// the operand, matching `resolve_wordcode_target`.
fn set_offset(code: &mut FunctionCodeBuilder, at: u32, operand: usize, target: u32) {
    let delta = i64::from(target) - (i64::from(at) + 1);
    let delta = i32::try_from(delta).expect("seed offset fits i32");
    assert!(
        code.set_operand(at, operand, Operand::Imm32(delta)),
        "seed offset operand {operand} at {at} is not writable"
    );
}

fn seed_corpus() -> Vec<(&'static str, BytecodeModule)> {
    vec![
        ("minimal", seed_minimal()),
        ("handlers", seed_handlers()),
        ("rich", seed_rich()),
        ("calls", seed_calls()),
        ("iterators", seed_iterators()),
        ("suspensions", seed_suspensions()),
        ("classes", seed_classes()),
        ("modules", seed_modules()),
        ("contexts", seed_contexts()),
    ]
}

/// Decode `bytes` and assert the admission boundary held.
///
/// Panics carry the seed name and a mutation description so a failure names
/// the exact artifact instead of a byte offset in isolation.
fn assert_admission_holds(seed: &str, mutation: &str, bytes: &[u8]) {
    let decoded = std::panic::catch_unwind(|| decode_module(bytes))
        .unwrap_or_else(|_| panic!("{seed}: decoder panicked on {mutation}"));
    let Ok(module) = decoded else {
        return;
    };
    // A function's proof is established when it is first asked for; the
    // boundary holds when no proof is handed out for an unverifiable module.
    if (0..module.module().functions.len()).all(|function| module.function(function).is_ok()) {
        otter_bytecode::verify_module_at_base(module.module(), module.function_base())
            .unwrap_or_else(|error| {
                panic!("{seed}: admitted an unverifiable module on {mutation}: {error}")
            });
    }
}

#[test]
fn seeds_are_admitted_and_round_trip() {
    for (name, module) in seed_corpus() {
        let bytes = encode_module(&module);
        let decoded =
            decode_module(&bytes).unwrap_or_else(|error| panic!("seed {name} rejected: {error:?}"));
        assert_eq!(
            decoded.module().functions.len(),
            module.functions.len(),
            "seed {name} lost functions across the codec"
        );
        assert_eq!(
            encode_module(decoded.module()),
            bytes,
            "seed {name} does not re-encode to the same bytes"
        );
    }
}

#[test]
fn single_byte_flips_never_panic_or_escape_verification() {
    for (name, module) in seed_corpus() {
        let bytes = encode_module(&module);
        for index in 0..bytes.len() {
            for mask in [0x01u8, 0x80, 0xa5, 0xff] {
                let mut mutated = bytes.clone();
                mutated[index] ^= mask;
                assert_admission_holds(
                    name,
                    &format!("byte {index} flipped with {mask:#04x}"),
                    &mutated,
                );
            }
        }
    }
}

#[test]
fn multi_byte_mutations_never_panic_or_escape_verification() {
    // One fixed seed per corpus entry keeps the sweep reproducible while
    // covering combinations a single-byte radius cannot reach.
    for (index, (name, module)) in seed_corpus().into_iter().enumerate() {
        let bytes = encode_module(&module);
        let mut rng = Rng::new(0x9e37_79b9_7f4a_7c15 ^ index as u64);
        for round in 0..2_000 {
            let mut mutated = bytes.clone();
            let edits = 1 + rng.below(4);
            for _ in 0..edits {
                let at = rng.below(mutated.len());
                mutated[at] ^= (rng.next() & 0xff) as u8;
            }
            assert_admission_holds(name, &format!("multi-byte round {round}"), &mutated);
        }
    }
}

#[test]
fn truncation_at_every_prefix_is_a_typed_rejection() {
    for (name, module) in seed_corpus() {
        let bytes = encode_module(&module);
        for length in 0..bytes.len() {
            let truncated = &bytes[..length];
            let decoded = std::panic::catch_unwind(|| decode_module(truncated))
                .unwrap_or_else(|_| panic!("{name}: decoder panicked on a {length}-byte prefix"));
            assert!(
                decoded.is_err(),
                "{name}: a {length}-byte prefix of a {} byte module was admitted",
                bytes.len()
            );
        }
    }
}

#[test]
fn trailing_and_inserted_bytes_never_escape_verification() {
    for (name, module) in seed_corpus() {
        let bytes = encode_module(&module);
        let mut appended = bytes.clone();
        appended.extend_from_slice(&[0xff; 32]);
        assert_admission_holds(name, "32 appended bytes", &appended);

        let mut rng = Rng::new(0xdead_beef_cafe_f00d);
        for round in 0..256 {
            let mut mutated = bytes.clone();
            let at = rng.below(mutated.len() + 1);
            mutated.insert(at, (rng.next() & 0xff) as u8);
            assert_admission_holds(name, &format!("insertion round {round}"), &mutated);
        }
    }
}

#[test]
fn tampered_length_prefixes_cannot_amplify_allocation() {
    // Every `u32` in the encoding is a candidate count. Driving each one to a
    // value far past the remaining input must be a typed rejection, not a
    // multi-gigabyte reservation.
    for (name, module) in seed_corpus() {
        let bytes = encode_module(&module);
        for index in 0..bytes.len().saturating_sub(4) {
            for value in [u32::MAX, u32::MAX / 2, 1 << 24] {
                let mut mutated = bytes.clone();
                mutated[index..index + 4].copy_from_slice(&value.to_le_bytes());
                assert_admission_holds(name, &format!("u32 at {index} set to {value}"), &mutated);
            }
        }
    }
}

#[test]
fn structural_mutations_are_typed_rejections() {
    let sparse = {
        let mut module = seed_rich();
        module.functions[1].id = 7;
        module
    };
    let dangling_constant = {
        let mut module = seed_rich();
        module.constants.clear();
        module
    };
    let short_register_window = {
        let mut module = seed_rich();
        module.functions[0].locals = 0;
        module.functions[0].scratch = 0;
        module
    };
    let dangling_context_scope = {
        let mut module = seed_calls();
        module.functions[0].scopes.clear();
        module
    };
    let dangling_class_hint = {
        let mut module = seed_rich();
        module.functions[0].class_hint_sites[0].class_function_id = 99;
        module
    };
    let aliased_immediate_destination = {
        let mut module = seed_minimal();
        let mut code = module.functions[0].code.to_builder();
        code.replace(
            0,
            Op::AddImm,
            &[
                Operand::Register(0),
                Operand::Register(0),
                Operand::Imm32(1),
            ],
        );
        module.functions[0].code = code.finish();
        module
    };
    let out_of_range_span = {
        let mut module = seed_rich();
        let mut spans: Vec<_> = module.functions[0].spans.iter().collect();
        spans[0].pc = 4_000;
        module.functions[0].spans = otter_bytecode::SpanTable::new(&spans);
        module
    };
    let closure_context_out_of_window = {
        let mut module = seed_calls();
        let mut code = module.functions[0].code.to_builder();
        code.replace(
            3,
            Op::MakeClosure,
            &[
                Operand::Register(1),
                Operand::ConstIndex(1),
                Operand::Register(300),
            ],
        );
        module.functions[0].code = code.finish();
        module
    };
    let reserved_context_slot = {
        let mut module = seed_contexts();
        let mut code = module.functions[0].code.to_builder();
        code.replace(
            5,
            Op::LoadContextSlotChecked,
            &[
                Operand::Register(4),
                Operand::Register(3),
                Operand::Imm32(i32::from(ContextCoord::RESERVED_SLOT)),
            ],
        );
        module.functions[0].code = code.finish();
        module
    };
    let truncated_scope_table = {
        let mut module = seed_contexts();
        module.functions[0].scopes.truncate(1);
        module
    };
    let strict_extension_anchor = {
        let mut module = seed_contexts();
        module.functions[0].scopes[0].flags.strict = true;
        module
    };
    let duplicate_scope_slot = {
        let mut module = seed_contexts();
        let first = module.functions[0].scopes[0].slots[0].clone();
        module.functions[0].scopes[0].slots.push(first);
        module
    };
    let forwarded_arguments_name_another_context = {
        let mut module = seed_contexts();
        module.functions[0].mapped_argument_bindings[0].storage =
            ArgumentBindingStorage::Context { reg: 3, slot: 0 };
        module
    };
    let invalid_store_ref_mode = {
        let mut module = seed_contexts();
        let mut code = module.functions[0].code.to_builder();
        code.replace(
            15,
            Op::StoreRef,
            &[
                Operand::Register(4),
                Operand::Register(6),
                Operand::ConstIndex(0),
                Operand::Imm32(1 << 20),
            ],
        );
        module.functions[0].code = code.finish();
        module
    };
    let derived_return_in_a_base_constructor = {
        let mut module = seed_contexts();
        module.functions[1].is_derived_constructor = false;
        module
    };
    let call_argument_out_of_window = {
        let mut module = seed_calls();
        let mut code = module.functions[0].code.to_builder();
        code.replace(
            5,
            Op::Call,
            &[
                Operand::Register(3),
                Operand::Register(0),
                Operand::ConstIndex(1),
                Operand::Register(200),
            ],
        );
        module.functions[0].code = code.finish();
        module
    };
    let iterator_loop_leaves_the_function = {
        let mut module = seed_iterators();
        let mut code = module.functions[0].code.to_builder();
        code.replace(5, Op::Jump, &[Operand::Imm32(1_000_000)]);
        module.functions[0].code = code.finish();
        module
    };
    let suspension_target_outside_the_table = {
        let mut module = seed_suspensions();
        module.constants[2] = Constant::FunctionId { index: 9 };
        module
    };
    let private_name_of_the_wrong_constant_kind = {
        let mut module = seed_classes();
        module.constants[0] = Constant::Number {
            bits: 1.0f64.to_bits(),
        };
        module
    };
    let module_init_outside_the_table = {
        let mut module = seed_modules();
        module.module_inits[0].function_id = 42;
        module
    };

    let handler_target_out_of_range = {
        let mut module = seed_handlers();
        module.functions[0].handlers[0].target = 4_000;
        module
    };
    let handler_register_outside_window = {
        let mut module = seed_handlers();
        module.functions[0].handlers[1].exception = 300;
        module
    };
    let outer_handler_listed_first = {
        let mut module = seed_handlers();
        module.functions[0].handlers.swap(0, 1);
        module
    };

    for (name, module) in [
        ("sparse function ids", sparse),
        ("handler target out of range", handler_target_out_of_range),
        (
            "handler register outside the window",
            handler_register_outside_window,
        ),
        ("outer handler listed first", outer_handler_listed_first),
        ("dangling constant index", dangling_constant),
        ("short register window", short_register_window),
        (
            "context scope outside the scope table",
            dangling_context_scope,
        ),
        ("dangling class hint", dangling_class_hint),
        ("out-of-range span pc", out_of_range_span),
        (
            "immediate destination aliasing its left operand",
            aliased_immediate_destination,
        ),
        (
            "closure context outside the window",
            closure_context_out_of_window,
        ),
        ("reserved context slot", reserved_context_slot),
        ("truncated scope table", truncated_scope_table),
        ("strict extension anchor", strict_extension_anchor),
        ("duplicate scope slot", duplicate_scope_slot),
        (
            "forwarded arguments naming another context",
            forwarded_arguments_name_another_context,
        ),
        ("invalid StoreRef mode", invalid_store_ref_mode),
        (
            "ReturnDerived in a base constructor",
            derived_return_in_a_base_constructor,
        ),
        (
            "call argument outside the window",
            call_argument_out_of_window,
        ),
        (
            "iterator back edge leaving the function",
            iterator_loop_leaves_the_function,
        ),
        (
            "suspension target outside the function table",
            suspension_target_outside_the_table,
        ),
        (
            "private name of the wrong constant kind",
            private_name_of_the_wrong_constant_kind,
        ),
        (
            "module init outside the function table",
            module_init_outside_the_table,
        ),
    ] {
        assert!(
            otter_bytecode::verify_module(&module).is_err(),
            "{name} was accepted by the verifier"
        );
        let bytes = encode_module(&module);
        let decoded = std::panic::catch_unwind(|| decode_module(&bytes))
            .unwrap_or_else(|_| panic!("{name}: decoder panicked"));
        // Module-level records reject at decode; a function body rejects
        // when its proof is first asked for.
        let rejected = match decoded {
            Err(ModuleDecodeError::Verify(_)) => true,
            Ok(module) => (0..module.module().functions.len())
                .any(|function| module.function(function).is_err()),
            Err(_) => false,
        };
        assert!(rejected, "{name}: expected a typed verification rejection");
    }
}

#[test]
fn verification_cost_stays_linear_in_handler_nesting() {
    // The handler layout is a single pass over the instruction stream. A
    // module whose nesting depth doubles must not cost more than a small
    // multiple of the instruction count, so the depth cannot be used to
    // amplify verification work.
    fn nested_module(depth: usize) -> BytecodeModule {
        // Textual nesting, the shape a compiler emits: every range covers
        // the body, and each handler sits after the ranges it encloses.
        let mut code = FunctionCodeBuilder::new();
        code.push(Op::LoadUndefined, &[Operand::Register(0)]);
        let mut handlers = Vec::with_capacity(depth);
        for _ in 0..depth {
            let skip = code.push(Op::Jump, &[Operand::Imm32(0)]);
            let landing = code.next_pc();
            code.push(Op::LoadUndefined, &[Operand::Register(0)]);
            let after = code.next_pc();
            set_offset(&mut code, skip, 0, after);
            handlers.push(ExceptionHandler {
                start: 0,
                end: landing,
                target: landing,
                exception: 0,
            });
        }
        code.push(Op::ReturnUndefined, &[]);
        BytecodeModule {
            module: "file:///nested.js".to_string(),
            template_sites: Vec::new(),
            source_kind: SourceKind::JavaScript,
            functions: vec![Function {
                id: 0,
                name: "<main>".to_string(),
                locals: 1,
                code: code.finish(),
                handlers,
                module_url: "file:///nested.js".to_string(),
                ..Default::default()
            }],
            function_source: None,
            constants: Vec::new(),
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
        }
    }

    // Each artifact is well formed, so the verifier must ACCEPT it: a bound
    // that rejected deep-but-legal nesting would be a denial of service on
    // real code rather than a defence. The deepest case is the one a
    // superlinear analysis would fail to finish.
    for depth in [64, 512, 4_096] {
        otter_bytecode::verify_module(&nested_module(depth))
            .unwrap_or_else(|error| panic!("legal nesting of depth {depth} was rejected: {error}"));
    }
}

#[test]
fn template_utf16_storage_is_accounted_and_round_trips() {
    let mut module = seed_minimal();
    module.template_sites.push(TemplateSite {
        cooked: vec![Some(Vec::new()), None],
        raw: vec![String::new(), "\\u{}".to_owned()],
    });
    let before = module.retained_bytes();
    let mut units = Vec::with_capacity(32);
    units.extend([0, 0xd800, 0xfffd, 0xdc00, 0xd83d, 0xde00]);
    let bytes = units.capacity() as u64 * 2;
    module.template_sites[0].cooked[0] = Some(units);
    assert_eq!(module.retained_bytes(), before + bytes);
    let encoded = encode_module(&module);
    let decoded = decode_module(&encoded).expect("decode");
    assert_eq!(decoded.module().template_sites, module.template_sites);
}

#[test]
fn string_constants_charge_only_spilled_units_and_preserve_surrogates() {
    let mut module = seed_minimal();
    for len in [0, 1, 15, 16, 17, 64] {
        let utf16 = std::iter::repeat_n(0xd800, len).collect();
        module.constants.push(Constant::StringLiteral { utf16 });
        let utf16 = std::iter::repeat_n(0xdc00, len).collect();
        module.constants.push(Constant::String { utf16 });
    }
    let decoded = decode_module(&encode_module(&module)).unwrap();
    assert_eq!(decoded.module().constants, module.constants);
    for constant in &decoded.module().constants {
        if let Constant::String { utf16 } | Constant::StringLiteral { utf16 } = constant {
            assert_eq!(utf16.spilled(), utf16.len() > 16);
            assert_eq!(
                constant.retained_bytes(),
                if utf16.spilled() {
                    (utf16.capacity() * size_of::<u16>()) as u64
                } else {
                    0
                }
            );
        }
    }
}
