//! Portable global data graphs, named callbacks and suspended frames.
//!
//! # Contents
//! Iterative capture, bounded structural validation and two-phase restoration.
//!
//! # Invariants
//! Capture borrows an immutable heap throughout. Only first-discovery ordinals
//! cross the boundary. No page, native pointer, bytecode or host authority is
//! decoded. Every reference resolves before allocation in the target heap.
//! All restore shells stay in one collector-traced scope until publication.
//! Async and generator frames include source and layout for comparison only. The host
//! owns work limits, checkpoint confidentiality and storage integrity.
//!
//! # See also
//! [`super::IsolateSnapshot`] for process-local execution state.

#[cfg(test)]
mod decoder_tests;
mod frames;
mod functions;
mod jobs;

use crate::{Interpreter, Local, NativeCtx, NativeError, NativeScope, Value, array, object};
use frames::{bindings, generators};
use otter_gc::{
    image_codec::{ImageReader, ImageWriter},
    raw::RawGc,
};
use std::collections::{HashMap, HashSet};

const MAX_BYTES: usize = 8 * 1024 * 1024;
// Keep a full half-range of headroom for the VM's wrapping hot counter.
// A decoded counter must never start within a few charges of rollover.
pub(crate) const MAX_SPENT: u64 = u64::MAX / 2;
const MAX_VALUES: usize = 65536;
const MAX_KEYS: usize = 256;
const LIMIT: &str = "global snapshot exceeds data limits";
const UNSUPPORTED: &str = "expected plain data records, ordinary arrays or primitive values";
const INVALID: &str = "invalid global snapshot";
const UNDEFINED: u8 = 0;
const NULL: u8 = 1;
const FALSE: u8 = 2;
const TRUE: u8 = 3;
const NUMBER: u8 = 4;
const STRING: u8 = 5;
const REFERENCE: u8 = 6;
const HOLE: u8 = 7;
const OBJECT: u8 = 8;
const BARE: u8 = 9;
const ARRAY: u8 = 10;
const PROMISE: u8 = 11;
const GENERATOR: u8 = 12;

#[derive(Default)]
struct Encoder {
    output: ImageWriter,
    ids: HashMap<RawGc, usize>,
    environments: HashMap<RawGc, usize>,
    results: HashSet<RawGc>,
    pending: Vec<Value>,
    values: usize,
}

impl Encoder {
    fn string(&mut self, s: &str) -> Result<(), &'static str> {
        if self
            .output
            .byte_len()
            .saturating_add(s.len())
            .saturating_add(4)
            > MAX_BYTES
        {
            return Err(LIMIT);
        }
        self.output.str(s);
        Ok(())
    }

    fn value(&mut self, vm: &Interpreter, value: Value) -> Result<(), &'static str> {
        let heap = vm.gc_heap();
        if value.is_undefined() {
            self.output.u8(UNDEFINED);
        } else if value.is_null() {
            self.output.u8(NULL);
        } else if let Some(b) = value.as_boolean() {
            self.output.u8(if b { TRUE } else { FALSE });
        } else if let Some(n) = value.as_number() {
            self.output.u8(NUMBER);
            let n = n.as_f64();
            self.output
                .u64(if n.is_nan() { f64::NAN } else { n }.to_bits());
        } else if let Some(s) = value.as_string(heap) {
            if s.len() as usize > MAX_BYTES {
                return Err(LIMIT);
            }
            self.output.u8(STRING);
            self.string(&String::from_utf16(&s.to_utf16_vec(heap)).map_err(|_| UNSUPPORTED)?)?;
        } else {
            let key = if let Some(a) = value.as_array() {
                a.raw()
            } else if let Some(p) = value.as_promise() {
                p.raw()
            } else if let Some(g) = value.as_generator() {
                g.raw()
            } else if let Some(o) = value.as_object() {
                o.raw()
            } else {
                return Err(UNSUPPORTED);
            };
            let index = self.ids.entry(key).or_insert_with(|| {
                self.pending.push(value);
                self.pending.len() - 1
            });
            self.output.u8(REFERENCE);
            self.output.len(*index);
        }
        Ok(())
    }

    fn count(&mut self, n: usize) -> Result<(), &'static str> {
        self.values = self.values.checked_add(n).ok_or(LIMIT)?;
        if self.values > MAX_VALUES {
            return Err(LIMIT);
        }
        self.output.len(n);
        Ok(())
    }

    fn property(
        &mut self,
        vm: &Interpreter,
        obj: object::JsObject,
        key: &str,
    ) -> Result<(), &'static str> {
        let desc = object::get_own_descriptor(obj, vm.gc_heap(), key)
            .ok_or("missing global snapshot property")?;
        let object::DescriptorKind::Data { value } = desc.kind else {
            return Err(UNSUPPORTED);
        };
        self.output.u8(desc.flags.bits());
        self.string(key)?;
        self.value(vm, value)
    }

    fn node(
        &mut self,
        vm: &Interpreter,
        value: Value,
        functions: &[(&str, Value)],
    ) -> Result<(), &'static str> {
        let heap = vm.gc_heap();
        if let Some(a) = value.as_array() {
            if !array::is_ordinary_dense(a, heap) {
                return Err(UNSUPPORTED);
            }
            self.output.u8(ARRAY);
            let len = array::len(a, heap);
            self.count(len)?;
            for i in 0..len {
                if array::has_own_element(a, heap, i) {
                    self.value(vm, array::get(a, heap, i))?;
                } else {
                    self.output.u8(HOLE);
                }
            }
            return Ok(());
        }
        if let Some(p) = value.as_promise() {
            if !self.results.contains(&p.raw()) {
                return Err("snapshot promise has no portable producer");
            }
            self.output.u8(PROMISE);
            return Ok(());
        }
        if let Some(iterator) = value.as_generator() {
            self.output.u8(GENERATOR);
            return generators::capture(vm, self, iterator, functions);
        }
        let o = value.as_object().ok_or(UNSUPPORTED)?;
        if o == *vm.global_this()
            || vm.is_callable_runtime(&value)
            || !object::is_extensible(o, heap)
        {
            return Err(UNSUPPORTED);
        }
        let (_, parent) = object::plain_record::layout(o, heap, vm.object_prototype_object_opt())
            .ok_or(UNSUPPORTED)?;
        self.output.u8(if parent.is_some() { OBJECT } else { BARE });
        object::with_properties(o, heap, |props| {
            let count = props.keys().count();
            if count > MAX_KEYS || props.symbol_keys().next().is_some() {
                return Err(UNSUPPORTED);
            }
            self.count(count)?;
            for key in props.keys() {
                self.property(vm, o, key)?;
            }
            Ok(())
        })
    }
}

fn check_names(names: &[&str]) -> Result<(), &'static str> {
    let mut seen = HashSet::new();
    if names.is_empty() || names.len() > MAX_KEYS || names.iter().any(|name| !seen.insert(*name)) {
        return Err("expected 1..256 distinct global property names");
    }
    Ok(())
}

/// Per-role authorization for a portable checkpoint. Both hosts choose
/// their lists independently. An empty list denies that role.
#[derive(Clone, Copy, Debug, Default)]
pub struct CheckpointBindings<'a> {
    /// Zero-argument microtasks.
    pub callbacks: &'a [&'a str],
    /// Ready and downstream Promise handlers.
    pub reactions: &'a [&'a str],
    /// Async functions allowed to resume after await.
    pub resumes: &'a [&'a str],
    /// Synchronous generator functions allowed to resume after yield.
    pub generators: &'a [&'a str],
}

/// Capture selected own data properties without invoking JavaScript.
///
/// # Errors
/// Rejects unsupported values, missing names and oversized graphs.
pub fn capture(
    vm: &Interpreter,
    names: &[&str],
    bindings: CheckpointBindings<'_>,
) -> Result<Vec<u8>, &'static str> {
    check_names(names)?;
    let mut encoder = Encoder::default();
    let functions = functions::bindings_for(vm, bindings.generators)?;
    let spent = vm.work_budget_stats().work_units_executed;
    if spent > MAX_SPENT {
        return Err(LIMIT);
    }
    encoder.output.u64(spent);
    jobs::capture(vm, bindings, &mut encoder)?;
    encoder.count(names.len())?;
    for key in names {
        encoder.property(vm, *vm.global_this(), key)?;
    }
    let mut next = 0;
    while next < encoder.pending.len() {
        encoder.node(vm, encoder.pending[next], &functions)?;
        next += 1;
    }
    if encoder.output.byte_len() > MAX_BYTES {
        return Err(LIMIT);
    }
    Ok(encoder.output.into_bytes())
}

enum Field<'a> {
    Primitive(u8),
    Number(f64),
    String(&'a str),
    Ref(usize),
}

struct Node<'a> {
    kind: u8,
    fields: Vec<(Option<(&'a str, object::PropertyFlags)>, Field<'a>)>,
}

/// A fully checked graph borrowing its strings from the input.
pub struct GlobalData<'a> {
    spent: u64,
    jobs: jobs::Queue<'a>,
    environments: Vec<bindings::Environment<'a>>,
    generators: Vec<(usize, &'a str, frames::Resume<'a>)>,
    roots: Node<'a>,
    nodes: Vec<Node<'a>>,
}

struct Reader<'a> {
    input: ImageReader<'a>,
    remaining: usize,
    discovered: usize,
}

impl<'a> Reader<'a> {
    fn field(&mut self, indexed: bool) -> Option<Field<'a>> {
        Some(match self.input.u8()? {
            tag @ (UNDEFINED | NULL | FALSE | TRUE) => Field::Primitive(tag),
            HOLE if indexed => Field::Primitive(HOLE),
            NUMBER => {
                let n = f64::from_bits(self.input.u64()?);
                if n.is_nan() && n.to_bits() != f64::NAN.to_bits() {
                    return None;
                }
                Field::Number(n)
            }
            STRING => Field::String(self.input.str()?),
            REFERENCE => {
                let id = self.input.u32()? as usize;
                if id > self.discovered {
                    return None;
                }
                if id == self.discovered {
                    self.discovered += 1;
                }
                Field::Ref(id)
            }
            _ => return None,
        })
    }

    fn node(&mut self, kind: u8) -> Option<Node<'a>> {
        let indexed = kind == ARRAY;
        let count = self.input.record_count(if indexed { 1 } else { 6 })?;
        self.remaining = self.remaining.checked_sub(count)?;
        if !indexed && count > MAX_KEYS {
            return None;
        }
        let mut seen = HashSet::new();
        let mut fields = Vec::with_capacity(count);
        for _ in 0..count {
            let key = if indexed {
                None
            } else {
                let bits = self.input.u8()?;
                if bits & !object::PropertyFlags::data_default().bits() != 0 {
                    return None;
                }
                let key = self.input.str()?;
                if !seen.insert(key) {
                    return None;
                }
                Some((key, object::PropertyFlags::from_bits(bits)))
            };
            let field = self.field(indexed)?;
            fields.push((key, field));
        }
        Some(Node { kind, fields })
    }
}

impl<'a> GlobalData<'a> {
    /// Validate the entire graph against an ordered host allowlist.
    ///
    /// # Errors
    /// Rejects truncation, duplicate keys, invalid references, trailing data
    /// and any difference from the expected root names.
    pub fn decode(
        bytes: &'a [u8],
        names: &[&str],
        bindings: CheckpointBindings<'_>,
    ) -> Result<Self, &'static str> {
        check_names(names)?;
        if bytes.len() > MAX_BYTES {
            return Err(LIMIT);
        }
        let mut reader = Reader {
            input: ImageReader::new(bytes),
            remaining: MAX_VALUES,
            discovered: 0,
        };
        let spent = reader.input.u64().ok_or(INVALID)?;
        if spent > MAX_SPENT {
            return Err(LIMIT);
        }
        let mut environments = Vec::new();
        let generator_functions = bindings.generators;
        let jobs = jobs::decode(&mut reader, bindings, &mut environments)?;
        let roots = reader.node(OBJECT).ok_or(INVALID)?;
        if !roots
            .fields
            .iter()
            .filter_map(|(key, _)| key.map(|p| p.0))
            .eq(names.iter().copied())
        {
            return Err("global snapshot names do not match the host allowlist");
        }
        if !generator_functions.is_empty() {
            check_names(generator_functions)?;
        }
        let mut generators = Vec::new();
        let mut nodes = Vec::new();
        while nodes.len() < reader.discovered {
            let kind = reader.input.u8().ok_or(INVALID)?;
            if kind == GENERATOR {
                let id = nodes.len();
                let name = reader.input.str().ok_or(INVALID)?;
                if !generator_functions.contains(&name) {
                    return Err("unlisted generator function");
                }
                let resume = frames::decode(&mut reader, false, &mut environments)?;
                generators.push((id, name, resume));
                nodes.push(Node {
                    kind,
                    fields: Vec::new(),
                });
                continue;
            }
            if kind == PROMISE {
                nodes.push(Node {
                    kind,
                    fields: Vec::new(),
                });
                continue;
            }
            if !matches!(kind, OBJECT | BARE | ARRAY) {
                return Err(INVALID);
            }
            nodes.push(reader.node(kind).ok_or(INVALID)?);
        }
        jobs::validate_results(&jobs, &nodes)?;
        if !reader.input.is_empty() {
            return Err(INVALID);
        }
        Ok(Self {
            jobs,
            generators,
            environments,
            spent,
            roots,
            nodes,
        })
    }

    /// Preflight the donor's cumulative charges before creating a target.
    #[must_use]
    pub fn fits_budget(&self, budget: crate::WorkBudget) -> bool {
        budget.admits_snapshot_work(self.spent)
    }

    /// Install on a fresh, unpublished target. Discard the target on failure.
    ///
    /// # Errors
    /// Rejects existing global properties and propagates VM allocation errors.
    pub fn install(&self, vm: &mut Interpreter) -> Result<(), NativeError> {
        for (key, _) in &self.roots.fields {
            let (key, _) = key.expect("root key");
            if object::get_own_descriptor(*vm.global_this(), vm.gc_heap(), key).is_some()
                || !matches!(vm.read_global_lexical(key), Ok(None))
            {
                return Err(NativeError::TypeError {
                    name: "global snapshot",
                    reason: format!("existing binding {key:?}"),
                });
            }
        }
        NativeCtx::with_host_context(vm, crate::NativeCallInfo::default_call(), None, |ctx| {
            ctx.scope(|mut scope| {
                let mut shells = Vec::with_capacity(self.nodes.len());
                for node in &self.nodes {
                    shells.push(match node.kind {
                        GENERATOR => generators::shell(&mut scope)?,
                        PROMISE => {
                            let handle = crate::promise_dispatch::pending_runtime_rooted(
                                scope.context().interp_mut(),
                                &mut [],
                                &mut [],
                            )?;
                            scope.value(Value::promise(handle))
                        }
                        ARRAY => scope.array(node.fields.len())?,
                        BARE => scope.bare_object()?,
                        OBJECT if node.has_default_slots() => {
                            // Install an ordinary shape before filling references. Defining
                            // keys individually can put a restored record in dictionary
                            // mode, which makes its next checkpoint nonportable.
                            let keys = node
                                .fields
                                .iter()
                                .map(|(key, _)| key.expect("object key").0)
                                .collect::<Vec<_>>();
                            let layout = scope.object_layout(&keys)?;
                            scope.object_of_layout(layout)?
                        }
                        _ => scope.object()?,
                    });
                }
                for (node, target) in self.nodes.iter().zip(&shells) {
                    node.fill(&mut scope, *target, &shells, node.has_default_slots())?;
                }
                let mut environments = bindings::Environments::new(&self.environments);
                for (id, name, resume) in &self.generators {
                    generators::install(
                        &mut scope,
                        &shells,
                        shells[*id],
                        name,
                        resume,
                        &mut environments,
                    )?;
                }
                let global = scope.global_this();
                self.roots.fill(&mut scope, global, &shells, false)?;
                jobs::install(&mut scope, &self.jobs, &shells, &mut environments)?;
                environments.install(&mut scope, &shells)
            })
        })?;
        vm.inherit_snapshot_work(self.spent)
    }
}

impl Field<'_> {
    fn materialize<'s>(
        &self,
        scope: &mut NativeScope<'s, '_>,
        shells: &[Local<'s>],
    ) -> Result<Local<'s>, NativeError> {
        Ok(match self {
            Field::Primitive(UNDEFINED) => scope.undefined(),
            Field::Primitive(NULL) => scope.null(),
            Field::Primitive(b) => scope.boolean(*b == TRUE),
            Field::Number(n) => scope.number(*n),
            Field::String(s) => scope.string(s)?,
            Field::Ref(id) => shells[*id],
        })
    }
}

impl Node<'_> {
    fn has_default_slots(&self) -> bool {
        self.kind == OBJECT
            && self.fields.iter().all(|(key, _)| {
                key.is_some_and(|(_, flags)| flags == object::PropertyFlags::data_default())
            })
    }

    fn fill<'s>(
        &self,
        scope: &mut NativeScope<'s, '_>,
        target: Local<'s>,
        shells: &[Local<'s>],
        slotted: bool,
    ) -> Result<(), NativeError> {
        for (index, (key, field)) in self.fields.iter().enumerate() {
            if matches!(field, Field::Primitive(HOLE)) {
                continue;
            }
            let value = field.materialize(scope, shells)?;
            if slotted {
                scope.set_slot(target, index, value)?;
            } else if let Some((key, flags)) = key {
                scope.define(target, key, value, *flags)?;
            } else {
                scope.set_index(target, index, value)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(flags: u8, tag: u8) -> ImageWriter {
        let mut image = ImageWriter::new();
        image.u64(0);
        image.len(0);
        image.len(1);
        image.u8(flags);
        image.str("x");
        image.u8(tag);
        image
    }

    #[test]
    fn spent_prefix_is_bounded_and_separate_from_graph_framing() {
        let mut bytes = root(0, NULL).into_bytes();
        for spent in [0, 1, MAX_SPENT - 1, MAX_SPENT, MAX_SPENT + 1, u64::MAX] {
            bytes[..8].copy_from_slice(&spent.to_le_bytes());
            for end in 0..bytes.len() {
                assert!(
                    GlobalData::decode(&bytes[..end], &["x"], CheckpointBindings::default())
                        .is_err()
                );
            }
            let decoded = GlobalData::decode(&bytes, &["x"], CheckpointBindings::default());
            if spent <= MAX_SPENT {
                assert_eq!(decoded.unwrap().spent, spent);
            } else {
                assert!(decoded.is_err());
            }
        }
    }

    #[test]
    fn single_bit_mutations_never_admit_dangling_references() {
        let mut image = root(0, REFERENCE);
        image.u32(0);
        image.u8(ARRAY);
        image.len(2);
        for id in [0, 1] {
            image.u8(REFERENCE);
            image.u32(id);
        }
        image.u8(OBJECT);
        image.len(0);
        let mut bytes = image.into_bytes();
        assert_eq!(
            GlobalData::decode(&bytes, &["x"], CheckpointBindings::default())
                .unwrap()
                .nodes
                .len(),
            2
        );
        for bit in 0..bytes.len() * 8 {
            let mask = 1 << (bit % 8);
            bytes[bit / 8] ^= mask;
            if let Ok(graph) = GlobalData::decode(&bytes, &["x"], CheckpointBindings::default()) {
                for node in std::iter::once(&graph.roots).chain(&graph.nodes) {
                    for (_, field) in &node.fields {
                        if let Field::Ref(id) = field {
                            assert!(*id < graph.nodes.len());
                        }
                    }
                }
            }
            bytes[bit / 8] ^= mask;
        }
    }

    #[test]
    fn rejects_invalid_graphs_before_install() {
        let invalid = |image: ImageWriter| {
            assert!(
                GlobalData::decode(&image.into_bytes(), &["x"], CheckpointBindings::default())
                    .is_err()
            );
        };
        invalid(root(0x80, NULL));
        invalid(root(0, HOLE));
        let mut number = root(0, NUMBER);
        number.u64(u64::MAX);
        invalid(number);
        for bad_id in [1, u32::MAX] {
            let mut image = root(0, REFERENCE);
            image.u32(bad_id);
            image.u8(OBJECT);
            image.len(0);
            invalid(image);
        }
        let mut duplicate = root(0, REFERENCE);
        duplicate.u32(0);
        duplicate.u8(OBJECT);
        duplicate.len(2);
        for _ in 0..2 {
            duplicate.u8(0);
            duplicate.str("same");
            duplicate.u8(NULL);
        }
        invalid(duplicate);
        let mut oversized = root(0, REFERENCE);
        oversized.u32(0);
        oversized.u8(ARRAY);
        oversized.len(MAX_VALUES);
        for _ in 0..MAX_VALUES {
            oversized.u8(HOLE);
        }
        invalid(oversized);
    }
}
