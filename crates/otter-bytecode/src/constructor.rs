//! Constructor field facts derived during bytecode verification.
//!
//! # Contents
//! - [Analysis] follows parameter values and aliases of this in source order.
//! - [ConstructorSource] separates capacity hints from complete initializers.
//!
//! # Invariants
//! Only a straight-line base constructor with distinct data stores and no
//! other effects can supply executable stores. The runtime still proves the
//! live prototype chain and layout. Names remain indices into this body’s
//! constant pool. No serialized input supplies a proof.
//!
//! # See also
//! [crate::verifier::VerifiedFunction] retains the result of the scan.

#![forbid(unsafe_code)]
use crate::{Constant, Function, Op, WordInstruction, opcode_schema::opcode_schema};
use std::sync::Arc;

/// A complete straight-line constructor up to its first return.
#[derive(Debug, PartialEq, Eq)]
pub struct SimpleConstructorInit {
    /// Stores in program order, each with a unique key.
    pub fields: Box<[SimpleConstructorField]>,
    /// Logical PC of the terminal return.
    pub return_pc: u32,
    /// Cost of the prefix excluding the return.
    pub prefix_work: u64,
}

/// A data write to the receiver.
#[derive(Debug, PartialEq, Eq)]
pub struct SimpleConstructorField {
    /// Property name in the owning constant pool.
    pub name: u32,
    /// Value available on entry.
    pub source: FieldSource,
}

/// Constructor facts shared with the executable body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ConstructorSource {
    /// No useful own stores.
    #[default]
    Empty,
    /// Complete initializer, subject to live layout guards.
    Initialize(Arc<SimpleConstructorInit>),
    /// Capacity information only. The original body must still run.
    Reserve(Arc<[u32]>),
}

/// A source independent of every intervening store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldSource {
    /// An incoming parameter home.
    Parameter(u16),
    /// A signed literal.
    Int32(i32),
    /// The undefined value.
    Undefined,
}

impl ConstructorSource {
    /// Constant indices of distinct own names in first-store order.
    pub fn names(&self) -> impl ExactSizeIterator<Item = u32> {
        let count = match self {
            Self::Empty => 0,
            Self::Initialize(init) => init.fields.len(),
            Self::Reserve(names) => names.len(),
        };
        (0..count).map(|index| match self {
            Self::Empty => unreachable!(),
            Self::Initialize(init) => init.fields[index].name,
            Self::Reserve(names) => names[index],
        })
    }

    /// Heap storage shared by the verified and executable function.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        let header = 2 * std::mem::size_of::<usize>();
        let bytes = match self {
            Self::Empty => 0,
            Self::Initialize(init) => {
                header
                    + std::mem::size_of::<SimpleConstructorInit>()
                    + std::mem::size_of_val(&*init.fields)
            }
            Self::Reserve(names) => header + std::mem::size_of_val(&**names),
        };
        bytes as u64
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Unknown,
    This,
    Source(FieldSource),
}

pub(crate) struct Analysis<'a> {
    function: &'a Function,
    constants: &'a [Constant],
    registers: Vec<Origin>,
    seen: rustc_hash::FxHashSet<&'a [u16]>,
    fields: Vec<SimpleConstructorField>,
    simple: bool,
    prefix_work: u64,
    terminal: Option<u32>,
}

impl<'a> Analysis<'a> {
    pub(crate) fn new(
        function: &'a Function,
        constants: &'a [Constant],
        width: u16,
    ) -> Option<Self> {
        let facts = function.code.facts();
        if !facts.constructor_candidate || function.contains_direct_eval || function.is_arrow {
            return None;
        }
        let simple = !function.is_derived_constructor
            && !function.is_method
            && !function.has_rest
            && !function.needs_arguments
            && !function.is_async
            && !function.is_generator
            && !function.is_async_generator
            && function.scopes.is_empty();
        let mut registers = vec![Origin::Unknown; usize::from(width)];
        for i in 0..function.param_count.min(width) {
            registers[usize::from(i)] = Origin::Source(FieldSource::Parameter(i));
        }
        Some(Self {
            function,
            constants,
            registers,
            seen: Default::default(),
            fields: Vec::new(),
            simple,
            prefix_work: 0,
            terminal: None,
        })
    }

    /// Called only after the current word has passed its operand checks.
    pub(crate) fn observe(&mut self, pc: usize, inst: &WordInstruction) {
        if self.terminal.is_some() {
            return;
        }
        let code = &self.function.code;
        let word = |i| code.operand_word(inst, i).expect("checked operand");
        let reg = |i| word(i) as usize;
        let registers = &mut self.registers;
        match inst.op {
            Op::LoadThis => registers[reg(0)] = Origin::This,
            Op::Move => registers[reg(0)] = registers[reg(1)],
            Op::LoadInt32 => registers[reg(0)] = Origin::Source(FieldSource::Int32(word(1) as i32)),
            Op::LoadUndefined => registers[reg(0)] = Origin::Source(FieldSource::Undefined),
            Op::StoreProperty | Op::StorePropertyStrict => {
                let name = word(1);
                let receiver = registers[reg(0)];
                let value = registers[reg(2)];
                registers[reg(3)] = Origin::Unknown;
                if receiver == Origin::This
                    && let Some(Constant::String { utf16 }) = self.constants.get(name as usize)
                    && self.seen.insert(utf16.as_slice())
                    && !utf16.iter().copied().eq("__proto__".encode_utf16())
                {
                    let source = if let Origin::Source(source) = value {
                        source
                    } else {
                        self.simple = false;
                        FieldSource::Undefined
                    };
                    self.fields.push(SimpleConstructorField { name, source });
                } else {
                    self.simple = false;
                }
            }
            Op::ReturnUndefined
                if self.simple
                    && !self.fields.is_empty()
                    && self.fields.len() <= u16::MAX as usize =>
            {
                self.terminal = Some(pc as u32);
                return;
            }
            op => {
                self.simple = false;
                for (i, spec) in opcode_schema(op).operand_shape.prefix().iter().enumerate() {
                    if spec.register_access.writes() {
                        let start = reg(i);
                        registers[start..start + usize::from(spec.register_access.width())]
                            .fill(Origin::Unknown);
                    }
                }
            }
        }
        self.prefix_work += u64::from(inst.work_units());
    }

    pub(crate) fn finish(self) -> ConstructorSource {
        if let Some(return_pc) = self.terminal {
            ConstructorSource::Initialize(Arc::new(SimpleConstructorInit {
                fields: self.fields.into_boxed_slice(),
                return_pc,
                prefix_work: self.prefix_work,
            }))
        } else if self.fields.is_empty() {
            ConstructorSource::Empty
        } else {
            ConstructorSource::Reserve(self.fields.into_iter().map(|f| f.name).collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        ArgumentsObjectKind, BytecodeModule, Constant, Function, Instruction, Op, Operand,
        SourceKind,
    };

    use super::ConstructorSource;
    use crate::VerifiedBytecodeModule;

    fn instr(pc: u32, op: Op, operands: impl AsRef<[Operand]>) -> Instruction {
        Instruction {
            pc,
            op,
            operands: operands.as_ref().to_vec(),
        }
    }

    fn string_constant(text: &str) -> Constant {
        Constant::String {
            utf16: text.encode_utf16().collect(),
        }
    }

    fn source_for(code: Vec<Instruction>) -> ConstructorSource {
        VerifiedBytecodeModule::new(BytecodeModule {
            module: "<ctor-fast-path-test>".to_string(),
            template_sites: Vec::new(),
            source_kind: SourceKind::JavaScript,
            functions: vec![Function {
                id: 0,
                name: "Point".into(),
                span: (0, 0),
                locals: 2,
                scratch: 11,
                param_count: 2,
                length: 2,
                scopes: Vec::new(),
                is_strict: true,
                is_arrow: false,
                is_method: false,
                has_rest: false,
                is_async: false,
                is_generator: false,
                is_async_generator: false,
                is_derived_constructor: false,
                is_module: false,
                needs_arguments: false,
                arguments_object_kind: ArgumentsObjectKind::Unmapped,
                source_text_range: None,
                source_text_span: None,
                module_url: Default::default(),
                contains_direct_eval: false,
                primordial_iteration: false,
                ignores_this: false,
                asm_module: false,
                lazy: None,
                preparse: None,
                code: code.into(),
                spans: crate::SpanTable::default(),
                handlers: Vec::new(),
                number_hint_sites: Vec::new(),
                class_hint_sites: Vec::new(),
            }],
            constants: vec![
                string_constant("x"),
                string_constant("y"),
                string_constant("tag"),
            ],
            module_resolutions: Vec::new(),
            module_inits: Vec::new(),
            lazy_environments: Vec::new(),
            function_source: None,
        })
        .expect("valid bytecode fixture")
        .function(0)
        .unwrap()
        .constructor()
        .clone()
    }

    #[test]
    fn tracks_this_across_unrelated_field_value_computation() {
        let source = source_for(vec![
            instr(0, Op::LoadThis, [Operand::Register(4)]),
            instr(
                1,
                Op::AddImm,
                [
                    Operand::Register(5),
                    Operand::Register(0),
                    Operand::Imm32(1),
                ],
            ),
            instr(
                2,
                Op::StoreProperty,
                [
                    Operand::Register(4),
                    Operand::ConstIndex(0),
                    Operand::Register(5),
                    Operand::Register(6),
                ],
            ),
            instr(3, Op::ReturnUndefined, []),
        ]);

        assert!(matches!(source, ConstructorSource::Reserve(_)));
        assert!(source.names().eq([0]));
    }

    #[test]
    fn matches_point_style_field_initializer() {
        let source = source_for(vec![
            instr(0, Op::Move, [Operand::Register(2), Operand::Register(0)]),
            instr(1, Op::Move, [Operand::Register(3), Operand::Register(1)]),
            instr(2, Op::LoadThis, [Operand::Register(4)]),
            instr(3, Op::Move, [Operand::Register(5), Operand::Register(2)]),
            instr(
                4,
                Op::StoreProperty,
                [
                    Operand::Register(4),
                    Operand::ConstIndex(0),
                    Operand::Register(5),
                    Operand::Register(6),
                ],
            ),
            instr(5, Op::LoadThis, [Operand::Register(7)]),
            instr(6, Op::Move, [Operand::Register(8), Operand::Register(3)]),
            instr(
                7,
                Op::StoreProperty,
                [
                    Operand::Register(7),
                    Operand::ConstIndex(1),
                    Operand::Register(8),
                    Operand::Register(9),
                ],
            ),
            instr(8, Op::LoadThis, [Operand::Register(10)]),
            instr(9, Op::LoadInt32, [Operand::Register(11), Operand::Imm32(0)]),
            instr(
                10,
                Op::StoreProperty,
                [
                    Operand::Register(10),
                    Operand::ConstIndex(2),
                    Operand::Register(11),
                    Operand::Register(12),
                ],
            ),
            instr(11, Op::ReturnUndefined, []),
        ]);

        let ConstructorSource::Initialize(init) = source else {
            panic!("simple initializer");
        };
        assert_eq!(init.fields.len(), 3);
        assert_eq!(init.fields[0].name, 0);
        assert_eq!(init.fields[1].name, 1);
        assert_eq!(init.fields[2].name, 2);
        assert_eq!(init.fields[0].source, super::FieldSource::Parameter(0));
        assert_eq!(init.fields[1].source, super::FieldSource::Parameter(1));
        assert_eq!(init.fields[2].source, super::FieldSource::Int32(0));
        assert_eq!(init.return_pc, 11);
    }

    #[test]
    fn strict_stores_keep_signed_sources_and_kill_their_output_register() {
        let store = |pc, name, value, scratch| {
            instr(
                pc,
                Op::StorePropertyStrict,
                [
                    Operand::Register(2),
                    Operand::ConstIndex(name),
                    Operand::Register(value),
                    Operand::Register(scratch),
                ],
            )
        };
        let source = |scratch| {
            source_for(vec![
                instr(0, Op::LoadThis, [Operand::Register(2)]),
                instr(
                    1,
                    Op::LoadInt32,
                    [Operand::Register(3), Operand::Imm32(-73)],
                ),
                store(2, 0, 3, scratch),
                store(3, 1, 3, 5),
                instr(4, Op::ReturnUndefined, []),
            ])
        };
        let ConstructorSource::Initialize(init) = source(4) else {
            panic!("strict initializer");
        };
        assert!(
            init.fields
                .iter()
                .all(|field| field.source == super::FieldSource::Int32(-73))
        );
        let overwritten = source(3);
        assert!(matches!(overwritten, ConstructorSource::Reserve(_)));
        assert!(overwritten.names().eq([0, 1]));
    }

    #[test]
    fn rejects_duplicate_field_initializers() {
        let source = source_for(vec![
            instr(0, Op::LoadThis, [Operand::Register(2)]),
            instr(1, Op::Move, [Operand::Register(3), Operand::Register(0)]),
            instr(
                2,
                Op::StoreProperty,
                [
                    Operand::Register(2),
                    Operand::ConstIndex(0),
                    Operand::Register(3),
                    Operand::Register(4),
                ],
            ),
            instr(3, Op::LoadThis, [Operand::Register(5)]),
            instr(4, Op::LoadInt32, [Operand::Register(6), Operand::Imm32(1)]),
            instr(
                5,
                Op::StoreProperty,
                [
                    Operand::Register(5),
                    Operand::ConstIndex(0),
                    Operand::Register(6),
                    Operand::Register(7),
                ],
            ),
            instr(6, Op::ReturnUndefined, []),
        ]);

        assert!(matches!(source, ConstructorSource::Reserve(_)));
        assert!(source.names().eq([0]));
    }
}
