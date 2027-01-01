//! Text disassembler for [`crate::BytecodeModule`].
//!
//! Identical bytecode produces identical text byte-for-byte; the
//! format is consumed by golden tests.
//!
//! # Contents
//! - [`disassemble`] — render a whole module to a `String`.
//!
//! # Invariants
//! - PC is always rendered as 6 zero-padded decimal digits.
//! - Functions are emitted in `id` order; spans table is sorted by
//!   `pc`.
//! - Every operand renders as one whitespace-free token. Packed binding
//!   immediates render through their schema domain — a context coordinate as
//!   `d<depth>:s<slot>`, a scope index as `scope:<n>` — and fall back to
//!   `i32:<value>` when the word does not decode, so unverified input still
//!   disassembles.
//!
//! # See also
//! - [`crate::dump`] for the machine-readable form.
//! - [`crate::opcode_schema::ImmediateDomain`] for the immediate alphabets.

use std::fmt::Write;

use crate::opcode_schema::{ImmediateDomain, operand_spec_at};
use crate::{
    BindingStoreFallback, BytecodeModule, ContextCoord, Function, LookupGlobalMode,
    LookupRefTarget, MemberDefinition, MemberKind, Op, Operand, ScopeDescriptor, ScopeKind,
    SlotKind, SourceKind, StoreRefMode,
};

/// Disassemble `module` into the canonical text form.
#[must_use]
pub fn disassemble(module: &BytecodeModule) -> String {
    let mut out = String::new();
    let kind = match module.source_kind {
        SourceKind::JavaScript => "javascript",
        SourceKind::TypeScript => "typescript",
    };
    let _ = writeln!(
        out,
        "; otter bytecode dump — module={} source_kind={}",
        module.module, kind
    );
    for f in &module.functions {
        write_function(&mut out, f);
    }
    out
}

fn write_function(out: &mut String, f: &Function) {
    let _ = writeln!(out);
    let _ = writeln!(out, "function {} @ span={}-{}", f.name, f.span.0, f.span.1);
    let _ = writeln!(out, "  registers:  {}+{}", f.locals, f.scratch);
    let _ = writeln!(out, "  scopes:     {}", f.scopes.len());
    for (index, scope) in f.scopes.iter().enumerate() {
        write_scope(out, index, scope);
    }
    let _ = writeln!(out, "  feedback:   0");
    let _ = writeln!(out, "  bytecode:");
    for (pc, instr) in f.code.iter().enumerate() {
        let operands = f.code.operands(instr);
        let mut line = format!("    {pc:06}:  {}", instr.op.mnemonic());
        if !operands.is_empty() {
            line.push_str("  ");
            for (index, operand) in operands.iter().enumerate() {
                if index != 0 {
                    line.push(' ');
                }
                write_operand(&mut line, instr.op, index, operand);
            }
        }
        let _ = writeln!(out, "{line}");
    }
    if !f.handlers.is_empty() {
        let _ = writeln!(out, "  handlers:");
        for handler in &f.handlers {
            let _ = writeln!(
                out,
                "    {:06}..{:06} -> {:06} r{}",
                handler.start, handler.end, handler.target, handler.exception
            );
        }
    }
    let _ = writeln!(out, "  source_spans:");
    for s in &f.spans {
        let _ = writeln!(out, "    pc {:06} -> {}-{}", s.pc, s.span.0, s.span.1);
    }
}

fn write_scope(out: &mut String, index: usize, scope: &ScopeDescriptor) {
    let mut line = format!("    scope {index}: {}", scope_kind_name(scope.kind));
    for (set, flag) in [
        (scope.flags.strict, "strict"),
        (scope.flags.var_scope, "var_scope"),
        (scope.flags.has_extension, "extension"),
    ] {
        if set {
            line.push(' ');
            line.push_str(flag);
        }
    }
    let _ = writeln!(out, "{line}");
    for (slot_index, slot) in scope.slots.iter().enumerate() {
        let exported = if slot.exported { " exported" } else { "" };
        let _ = writeln!(
            out,
            "      slot {slot_index}: {} {}{exported}",
            slot.name,
            slot_kind_name(slot.kind)
        );
    }
}

fn write_operand(line: &mut String, op: Op, index: usize, operand: Operand) {
    match operand {
        Operand::Register(r) => {
            let _ = write!(line, "r{r}");
        }
        Operand::ConstIndex(k) => {
            let domain = operand_spec_at(op, index).and_then(|spec| spec.imm_domain);
            if !domain.is_some_and(|domain| write_immediate(line, domain, k as i32)) {
                let _ = write!(line, "k[{k}]");
            }
        }
        Operand::Imm32(value) => {
            let domain = operand_spec_at(op, index).and_then(|spec| spec.imm_domain);
            if !domain.is_some_and(|domain| write_immediate(line, domain, value)) {
                let _ = write!(line, "i32:{value}");
            }
        }
    }
}

/// Render one packed immediate; `false` when the word does not decode.
fn write_immediate(line: &mut String, domain: ImmediateDomain, value: i32) -> bool {
    if !domain.admits(value) {
        return false;
    }
    let _ = match domain {
        ImmediateDomain::ToPrimitiveHint => {
            let hint = crate::ToPrimitiveHint::from_index(value as u32).expect("verified hint");
            write!(line, "hint:{}", hint.as_token())
        }
        ImmediateDomain::ErrorKind => {
            let kind = crate::ErrorKind::from_index(value as u32).expect("verified error kind");
            write!(line, "{}", kind.class_name())
        }
        ImmediateDomain::WellKnown => {
            let symbol = crate::WellKnown::from_index(value as u32).expect("verified symbol");
            write!(line, "{}", symbol.description_text())
        }
        ImmediateDomain::IteratorCloseMode => match crate::IteratorCloseMode::from_imm32(value) {
            Some(mode) => write!(line, "{mode:?}"),
            None => return false,
        },
        ImmediateDomain::PrimitiveLiteral => {
            match crate::PrimitiveLiteral::from_imm32(value).expect("verified literal") {
                crate::PrimitiveLiteral::Null => write!(line, "null"),
                crate::PrimitiveLiteral::True => write!(line, "true"),
                crate::PrimitiveLiteral::False => write!(line, "false"),
            }
        }
        ImmediateDomain::NamespaceMode => match crate::NamespaceMode::from_imm32(value) {
            Some(mode) => write!(line, "{mode:?}"),
            None => return false,
        },
        ImmediateDomain::BindingFlag => write!(line, "{}", value != 0),
        ImmediateDomain::GlobalDeclaration => write!(
            line,
            "{:?}",
            crate::opcode_schema::GlobalDeclarationKind::from_imm32(value)
                .expect("verified declaration")
        ),
        ImmediateDomain::ScopeIndex => write!(line, "scope:{value}"),
        ImmediateDomain::ContextDepth => write!(line, "d{value}"),
        ImmediateDomain::ContextCoord => match ContextCoord::from_imm32(value) {
            Some(coord) => write!(line, "d{}:s{}", coord.depth, coord.slot),
            None => return false,
        },
        ImmediateDomain::LookupRefTarget => match LookupRefTarget::from_imm32(value) {
            LookupRefTarget::Slot(coord) => write!(line, "d{}:s{}", coord.depth, coord.slot),
            LookupRefTarget::Global { depth } => write!(line, "d{depth}:global"),
        },
        ImmediateDomain::LookupGlobalMode => match LookupGlobalMode::from_imm32(value) {
            Some(mode) => write!(line, "d{}:{}", mode.depth, strictness(mode.strict)),
            None => return false,
        },
        ImmediateDomain::StoreFallback => match BindingStoreFallback::from_imm32(value) {
            Some(fallback) => write!(line, "{}", fallback_name(fallback)),
            None => return false,
        },
        ImmediateDomain::StoreRefMode => match StoreRefMode::from_imm32(value) {
            Some(mode) => {
                match mode.slot {
                    Some(slot) => {
                        let _ = write!(line, "s{slot}:");
                    }
                    None => line.push_str("global:"),
                }
                write!(
                    line,
                    "{}:{}",
                    fallback_name(mode.fallback),
                    strictness(mode.strict)
                )
            }
            None => return false,
        },
        ImmediateDomain::MemberDefinition => match MemberDefinition::from_imm32(value) {
            Some(definition) => write!(
                line,
                "{}{}{}",
                match definition.kind {
                    MemberKind::Value => "method",
                    MemberKind::Getter => "get",
                    MemberKind::Setter => "set",
                    MemberKind::PrivateField => "private-field",
                },
                if definition.enumerable {
                    ":enumerable"
                } else {
                    ""
                },
                if definition.read_only {
                    ":read-only"
                } else {
                    ""
                },
            ),
            None => return false,
        },
    };
    true
}

const fn strictness(strict: bool) -> &'static str {
    if strict { "strict" } else { "sloppy" }
}

const fn fallback_name(fallback: BindingStoreFallback) -> &'static str {
    match fallback {
        BindingStoreFallback::Mutable => "mutable",
        BindingStoreFallback::ImmutableThrow => "immutable-throw",
        BindingStoreFallback::ImmutableIgnore => "immutable-ignore",
    }
}

const fn scope_kind_name(kind: ScopeKind) -> &'static str {
    match kind {
        ScopeKind::FunctionName => "function_name",
        ScopeKind::Callee => "callee",
        ScopeKind::Params => "params",
        ScopeKind::Body => "body",
        ScopeKind::Lexical => "lexical",
        ScopeKind::Block => "block",
        ScopeKind::Catch => "catch",
        ScopeKind::ForHead => "for_head",
        ScopeKind::Switch => "switch",
        ScopeKind::With => "with",
        ScopeKind::Class => "class",
        ScopeKind::ObjectHome => "object_home",
        ScopeKind::EvalVar => "eval_var",
        ScopeKind::EvalLexical => "eval_lexical",
        ScopeKind::Module => "module",
    }
}

const fn slot_kind_name(kind: SlotKind) -> &'static str {
    match kind {
        SlotKind::Var => "var",
        SlotKind::FunctionDecl => "function_decl",
        SlotKind::Arguments => "arguments",
        SlotKind::Param { checked: false } => "param",
        SlotKind::Param { checked: true } => "param(checked)",
        SlotKind::Let => "let",
        SlotKind::Const => "const",
        SlotKind::Class => "class",
        SlotKind::DerivedThis => "derived_this",
        SlotKind::FnSelfName => "fn_self_name",
        SlotKind::CatchParam { simple: false } => "catch_param",
        SlotKind::CatchParam { simple: true } => "catch_param(simple)",
        SlotKind::WithObject => "with_object",
        SlotKind::PrivateName => "private_name",
        SlotKind::PrivateMethod => "private_method",
        SlotKind::PrivateBrand => "private_brand",
        SlotKind::SuperHome => "super_home",
        SlotKind::ClassSelf => "class_self",
        SlotKind::ModuleEnv => "module_env",
        SlotKind::ImportMeta => "import_meta",
        SlotKind::Synthetic => "synthetic",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Instruction, ScopeFlags, SlotDescriptor, SpanEntry};

    #[test]
    fn empty_module_renders_banner_only() {
        let module = BytecodeModule {
            module: "test.ts".to_string(),
            template_sites: Vec::new(),
            source_kind: SourceKind::TypeScript,
            functions: vec![Function {
                id: 0,
                name: "<main>".into(),
                code: vec![Instruction {
                    pc: 0,
                    op: Op::Return,
                    operands: vec![Operand::Register(0)],
                }]
                .into(),
                spans: crate::SpanTable::new(&[SpanEntry {
                    pc: 0,
                    span: (0, 0),
                }]),
                ..Function::default()
            }],
            constants: vec![],
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        };
        let text = disassemble(&module);
        assert!(text.contains("; otter bytecode dump —"));
        assert!(text.contains("RETURN  r0"));
    }

    #[test]
    fn scopes_and_binding_immediates_render_through_their_domains() {
        let instruction =
            |pc: u32, op: Op, operands: Vec<Operand>| Instruction { pc, op, operands };
        let coord = |depth, slot| ContextCoord::new(depth, slot).unwrap().to_imm32();
        let code = vec![
            instruction(
                0,
                Op::CreateContext,
                vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::Imm32(0),
                ],
            ),
            instruction(
                1,
                Op::LoadContextSlot,
                vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::Imm32(coord(1, 2)),
                ],
            ),
            instruction(
                2,
                Op::ResolveLookupRef,
                vec![
                    Operand::Register(3),
                    Operand::Register(0),
                    Operand::ConstIndex(0),
                    Operand::Imm32(LookupRefTarget::Global { depth: 3 }.to_imm32()),
                ],
            ),
            instruction(
                3,
                Op::StoreRef,
                vec![
                    Operand::Register(2),
                    Operand::Register(3),
                    Operand::ConstIndex(0),
                    Operand::Imm32(
                        StoreRefMode {
                            slot: Some(4),
                            fallback: BindingStoreFallback::ImmutableThrow,
                            strict: true,
                        }
                        .to_imm32(),
                    ),
                ],
            ),
            instruction(
                4,
                Op::StoreLookupGlobal,
                vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::ConstIndex(0),
                    Operand::Imm32(
                        LookupGlobalMode {
                            depth: 2,
                            strict: false,
                        }
                        .to_imm32(),
                    ),
                ],
            ),
            instruction(
                5,
                Op::StoreLookupSlot,
                vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::ConstIndex(0),
                    Operand::Imm32(coord(0, 1)),
                    Operand::Imm32(BindingStoreFallback::ImmutableIgnore.to_imm32()),
                ],
            ),
            instruction(
                6,
                Op::LoadContextSlot,
                vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::Imm32(i32::from(u16::MAX)),
                ],
            ),
            instruction(7, Op::ReturnUndefined, vec![]),
        ];
        let module = BytecodeModule {
            module: "scopes.js".to_string(),
            template_sites: Vec::new(),
            source_kind: SourceKind::JavaScript,
            functions: vec![Function {
                id: 0,
                name: "f".into(),
                scopes: vec![ScopeDescriptor {
                    kind: ScopeKind::Body,
                    flags: ScopeFlags {
                        strict: false,
                        var_scope: true,
                        has_extension: true,
                    },
                    slots: vec![
                        SlotDescriptor {
                            name: "x".into(),
                            kind: SlotKind::Var,
                            exported: false,
                        },
                        SlotDescriptor {
                            name: "y".into(),
                            kind: SlotKind::Param { checked: true },
                            exported: true,
                        },
                    ],
                }],
                code: code.into(),
                ..Function::default()
            }],
            constants: vec![],
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        };
        let text = disassemble(&module);
        for expected in [
            "  scopes:     1\n    scope 0: body var_scope extension\n",
            "      slot 0: x var\n      slot 1: y param(checked) exported\n",
            "CREATE_CONTEXT  r0 r1 scope:0",
            "LOAD_CONTEXT_SLOT  r2 r0 d1:s2",
            "RESOLVE_LOOKUP_REF  r3 r0 k[0] d3:global",
            "STORE_REF  r2 r3 k[0] s4:immutable-throw:strict",
            "STORE_LOOKUP_GLOBAL  r2 r0 k[0] d2:sloppy",
            "STORE_LOOKUP_SLOT  r2 r0 k[0] d0:s1 immutable-ignore",
            "LOAD_CONTEXT_SLOT  r2 r0 i32:65535",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
    }

    #[test]
    fn all_opcodes_have_disassembly_snapshot() {
        let code: Vec<_> = crate::opcode_schema::OPCODE_SCHEMA
            .iter()
            .enumerate()
            .map(|(pc, schema)| Instruction {
                pc: pc as u32,
                op: schema.op,
                operands: fixture_operands(schema.op),
            })
            .collect();
        let spans = code
            .iter()
            .map(|instr| SpanEntry {
                pc: instr.pc,
                span: (instr.pc, instr.pc + 1),
            })
            .collect();
        let module = BytecodeModule {
            module: "all-opcodes.ts".to_string(),
            template_sites: Vec::new(),
            source_kind: SourceKind::TypeScript,
            functions: vec![Function {
                id: 0,
                name: "<all-opcodes>".into(),
                span: (0, code.len() as u32),
                locals: 8,
                scratch: 8,
                module_url: "all-opcodes.ts".into(),
                code: code.into(),
                spans,
                ..Function::default()
            }],
            constants: vec![],
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        };

        let actual = mnemonic_snapshot(&disassemble(&module));
        if std::env::var("DUMP_SNAPSHOT").is_ok() {
            std::fs::write("/tmp/snapshot.txt", &actual).unwrap();
        }
        assert_eq!(actual, ALL_OPCODE_MNEMONIC_SNAPSHOT);
    }

    fn fixture_operands(op: Op) -> Vec<Operand> {
        use crate::opcode_schema::opcode_schema;

        let shape = opcode_schema(op).operand_shape;
        let mut operands = shape
            .prefix()
            .iter()
            .enumerate()
            .map(|(index, spec)| fixture_operand(spec.kind, index as u32))
            .collect::<Vec<_>>();
        if let Some((count_index, tail)) = shape.variadic() {
            operands[count_index] = fixture_operand(shape.prefix()[count_index].kind, 1);
            operands.push(fixture_operand(tail.kind, operands.len() as u32));
        }
        operands
    }

    fn fixture_operand(kind: crate::opcode_schema::OperandKind, value: u32) -> Operand {
        use crate::opcode_schema::OperandKind;

        match kind {
            OperandKind::Register => Operand::Register(value as u16),
            OperandKind::ConstIndex => Operand::ConstIndex(value),
            OperandKind::Imm32 => Operand::Imm32(value as i32),
        }
    }

    fn mnemonic_snapshot(disassembly: &str) -> String {
        let mut snapshot = String::new();
        for line in disassembly.lines() {
            let trimmed = line.trim_start();
            if let Some((pc, rest)) = trimmed.split_once(":  ")
                && pc.chars().all(|ch| ch.is_ascii_digit())
                && let Some(mnemonic) = rest.split_whitespace().next()
            {
                let _ = writeln!(snapshot, "{pc} {mnemonic}");
            }
        }
        snapshot
    }

    const ALL_OPCODE_MNEMONIC_SNAPSHOT: &str = "\
000000 LOAD_UNDEFINED\n\
000001 LOAD_HOLE\n\
000002 RETURN\n\
000003 LOAD_STRING\n\
000004 LOAD_NUMBER\n\
000005 LOAD_INT32\n\
000006 LOAD_BIGINT\n\
000007 LOAD_REGEXP\n\
000008 LOAD_PRIMITIVE\n\
000009 CALL_METHOD_VALUE\n\
000010 ADD\n\
000011 SUB\n\
000012 MUL\n\
000013 DIV\n\
000014 REM\n\
000015 NEG\n\
000016 POW\n\
000017 BIT_AND\n\
000018 BIT_OR\n\
000019 BIT_XOR\n\
000020 BIT_NOT\n\
000021 SHL\n\
000022 SHR\n\
000023 USHR\n\
000024 TO_NUMBER\n\
000025 EQ\n\
000026 NEQ\n\
000027 LT\n\
000028 LE\n\
000029 GT\n\
000030 GE\n\
000031 ADD_IMM\n\
000032 SUB_IMM\n\
000033 BIT_AND_IMM\n\
000034 LT_IMM\n\
000035 EQ_IMM\n\
000036 NE_IMM\n\
000037 NOT\n\
000038 JUMP\n\
000039 JUMP_IF_TRUE\n\
000040 JUMP_IF_FALSE\n\
000041 JUMP_IF_NULLISH\n\
000042 MOVE\n\
000043 TDZ_ERROR\n\
000044 MAKE_FUNCTION\n\
000045 MAKE_CLOSURE\n\
000046 LOAD_CLOSURE_CONTEXT\n\
000047 LOAD_SELF\n\
000048 CREATE_CONTEXT\n\
000049 COPY_CONTEXT\n\
000050 LOAD_CONTEXT_SLOT\n\
000051 LOAD_CONTEXT_SLOT_CHECKED\n\
000052 STORE_CONTEXT_SLOT\n\
000053 STORE_CONTEXT_SLOT_CHECKED\n\
000054 BIND_THIS_CONTEXT_SLOT\n\
000055 CALL\n\
000056 TAIL_CALL\n\
000057 CALL_WITH_THIS\n\
000058 CALL_FORWARD_ARGUMENTS\n\
000059 LOAD_THIS\n\
000060 LOAD_NEW_TARGET\n\
000061 THROW\n\
000062 NEW_ERROR\n\
000063 GENERATOR_START\n\
000064 GET_ITERATOR\n\
000065 GET_ASYNC_ITERATOR\n\
000066 ITERATOR_NEXT\n\
000067 ITERATOR_CLOSE\n\
000068 ASYNC_ITERATOR_RETURN\n\
000069 CHECK_ITERATOR_RESULT\n\
000070 ARRAY_PUSH\n\
000071 SPREAD_APPEND\n\
000072 CALL_SPREAD\n\
000073 NEW\n\
000074 SUPER_CONSTRUCT\n\
000075 NEW_SPREAD\n\
000076 SUPER_CONSTRUCT_SPREAD\n\
000077 BIND_THIS_VALUE\n\
000078 LOAD_SUPER_PROPERTY\n\
000079 LOAD_SUPER_ELEMENT\n\
000080 SET_SUPER_PROPERTY\n\
000081 SET_SUPER_ELEMENT\n\
000082 GLOBAL_BINDING_EXISTS\n\
000083 STORE_GLOBAL_CHECKED\n\
000084 MAKE_CLASS\n\
000085 COLLECT_REST\n\
000086 RETURN_UNDEFINED\n\
000087 RETURN_DERIVED\n\
000088 NEW_OBJECT\n\
000089 LOAD_PROPERTY\n\
000090 STORE_PROPERTY\n\
000091 STORE_PROPERTY_STRICT\n\
000092 DELETE_PROPERTY\n\
000093 GET_PROTOTYPE\n\
000094 SET_PROTOTYPE\n\
000095 NEW_ARRAY\n\
000096 LOAD_ELEMENT\n\
000097 STORE_ELEMENT\n\
000098 STORE_ELEMENT_STRICT\n\
000099 HAS_PROPERTY\n\
000100 INSTANCEOF\n\
000101 EVAL\n\
000102 IS_EVAL_INTRINSIC\n\
000103 LOAD_GLOBAL_THIS\n\
000104 LOAD_GLOBAL_OR_THROW\n\
000105 COLLECT_ARGUMENTS\n\
000106 LOAD_ARGUMENTS_LENGTH\n\
000107 LOAD_ARGUMENTS_ELEMENT\n\
000108 LOAD_MAPPED_ARGUMENT\n\
000109 LOAD_GLOBAL_OR_UNDEFINED\n\
000110 DEFINE_GLOBAL_VAR\n\
000111 IMPORT_META_RESOLVE\n\
000112 IMPORT_NAMESPACE_DYNAMIC\n\
000113 IMPORT_NAMESPACE\n\
000114 EVALUATE_MODULE\n\
000115 MARK_MODULE_EVALUATED\n\
000116 STAR_REEXPORT\n\
000117 LOAD_IMPORT_BINDING\n\
000118 SYMBOL_LOAD\n\
000119 TYPEOF\n\
000120 TEST_TYPEOF\n\
000121 DELETE_ELEMENT\n\
000122 AWAIT\n\
000123 LOOSE_EQ\n\
000124 LOOSE_NEQ\n\
000125 FOR_IN_KEYS\n\
000126 COPY_DATA_PROPERTIES\n\
000127 DEFINE_OWN_PROPERTY\n\
000128 DEFINE_MEMBER\n\
000129 HAS_NAMED_PROPERTY\n\
000130 YIELD\n\
000131 TO_PRIMITIVE\n\
000132 DECLARE_GLOBAL_VAR\n\
000133 LOAD_LOOKUP_GLOBAL\n\
000134 STORE_LOOKUP_GLOBAL\n\
000135 TYPEOF_LOOKUP_GLOBAL\n\
000136 DELETE_LOOKUP_GLOBAL\n\
000137 NEW_PRIVATE_NAME\n\
000138 DEFINE_GLOBAL_FUNCTION\n\
000139 DECLARE_GLOBAL_LEX\n\
000140 STORE_GLOBAL_BINDING\n\
000141 INIT_GLOBAL_LEX\n\
000142 VALIDATE_GLOBAL_DECL\n\
000143 TO_OBJECT\n\
000144 TO_NUMERIC\n\
000145 PRIVATE_GET\n\
000146 PRIVATE_SET\n\
000147 YIELD_DELEGATE\n\
000148 DEFINE_DATA_PROPERTY\n\
000149 SET_FUNCTION_NAME\n\
000150 CLASS_CHECK\n\
000151 TO_PROPERTY_KEY\n\
000152 INCREMENT\n\
000153 PRIVATE_BRAND_CHECK\n\
000154 LOAD_LOOKUP_SLOT\n\
000155 GET_TEMPLATE_OBJECT\n\
000156 STORE_LOOKUP_SLOT\n\
000157 RESOLVE_LOOKUP_REF\n\
000158 STORE_REF\n\
000159 DECLARE_EVAL_VAR\n\
000160 DELETE_LOOKUP_SLOT\n\
000161 STORE_VAR_SCOPE\n\
000162 NEW_OBJECT_LITERAL\n\
000163 NEW_ARRAY_BOILERPLATE\n\
";
}
