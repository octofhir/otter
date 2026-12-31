//! Function object metadata helpers.
//!
//! This module centralizes the observable `name` / `length` surface shared by
//! ordinary functions, native functions, and bound functions. It keeps
//! `Function.prototype.bind` metadata composition out of the interpreter's
//! opcode arms while still routing descriptor reads, redefinition, and deletion
//! through the existing descriptor core.
//!
//! # Contents
//! - [`FunctionMetadataContext`] — metadata lookup and result allocation.
//! - Function source ranges are sliced before restoring escaped code units.
//! - [`ordinary_function_intrinsic_property`] — `f.name` / `f.length` value reads.
//! - Shared native and bound metadata slots keep built-in values in their owner.
//! - Bound-function own-property helpers for descriptor and enumeration APIs.
//!
//! # Invariants
//! - Native and bound metadata store up to two tagged values inline. A hole
//!   denotes an absent accessor, and deletion clears both traced slots.
//! - Bound-function `name` / `length` are own data properties:
//!   non-writable, non-enumerable, configurable.
//! - Bound-function metadata composes by reading the target callable's own
//!   `name` / `length` value first, then applying the `bound ` prefix and
//!   argument-count subtraction.
//! - Descriptor updates use `object::validate_descriptor_partial`; this module
//!   does not bypass ordinary descriptor compatibility rules.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-function.prototype.bind>
//! - <https://tc39.es/ecma262/#sec-setfunctionname>
//! - <https://tc39.es/ecma262/#sec-setfunctionlength>

#![forbid(unsafe_code)]

use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use std::collections::HashSet;

use crate::number::NumberValue;
use crate::object::{self, DescriptorKind, JsObject, PropertyDescriptor};
use crate::string::JsString;
use crate::{BoundFunction, ExecutionContext, Value, VmError};

/// Inline descriptor storage for the two metadata properties of a callable.
/// Only overrides own values. Holes distinguish absent accessor halves from
/// explicit JavaScript values and leave builtin slots free of managed edges.
#[derive(Debug, Clone)]
#[repr(C)]
pub(crate) struct MetadataProperty {
    first: Value,
    second: Value,
    flags: object::PropertyFlags,
    kind: MetadataKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum MetadataKind {
    Builtin,
    Deleted,
    Data,
    Accessor,
}

impl otter_gc::trace::ImageScalar for MetadataKind {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        (*self as u8).write_image_scalar(dst);
    }
}

otter_gc::image_record!(MetadataProperty, first, second, flags, kind);

impl crate::pelt::PeltField for MetadataProperty {
    fn pelt_trace(&mut self, visitor: &mut otter_gc::BodyTracer<'_>) {
        match self.kind {
            MetadataKind::Builtin | MetadataKind::Deleted => {}
            MetadataKind::Data => self.first.trace_body(visitor),
            MetadataKind::Accessor => {
                self.first.trace_body(visitor);
                self.second.trace_body(visitor);
            }
        }
    }
}

impl otter_gc::GcStore for MetadataProperty {
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(otter_gc::GcEdge) + ?Sized)) {
        self.first.visit_gc_edges(visitor);
        self.second.visit_gc_edges(visitor);
    }
}

impl MetadataProperty {
    pub(crate) const BUILTIN: Self = Self {
        first: Value::hole(),
        second: Value::hole(),
        flags: object::PropertyFlags::empty(),
        kind: MetadataKind::Builtin,
    };

    pub(crate) fn overridden(descriptor: PropertyDescriptor) -> Self {
        let (kind, first, second) = match descriptor.kind {
            DescriptorKind::Data { value } => (MetadataKind::Data, value, Value::hole()),
            DescriptorKind::Accessor { getter, setter } => (
                MetadataKind::Accessor,
                getter.unwrap_or(Value::hole()),
                setter.unwrap_or(Value::hole()),
            ),
        };
        Self {
            first,
            second,
            flags: descriptor.flags,
            kind,
        }
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        if matches!(self.kind, MetadataKind::Data | MetadataKind::Accessor) {
            crate::code_liveness::visit_value(&self.first, visitor);
            crate::code_liveness::visit_value(&self.second, visitor);
        }
    }

    pub(crate) fn present(&self) -> bool {
        self.kind != MetadataKind::Deleted
    }

    pub(crate) fn descriptor(
        &self,
        builtin: impl FnOnce() -> (Value, bool),
    ) -> Option<PropertyDescriptor> {
        let kind = match self.kind {
            MetadataKind::Deleted => return None,
            MetadataKind::Builtin => {
                let (value, configurable) = builtin();
                return Some(PropertyDescriptor::data(value, false, false, configurable));
            }
            MetadataKind::Data => DescriptorKind::Data { value: self.first },
            MetadataKind::Accessor => DescriptorKind::Accessor {
                getter: (!self.first.is_hole()).then_some(self.first),
                setter: (!self.second.is_hole()).then_some(self.second),
            },
        };
        Some(PropertyDescriptor {
            kind,
            flags: self.flags,
        })
    }

    pub(crate) fn enumerable(&self) -> bool {
        self.flags.enumerable()
    }

    pub(crate) fn sealed(&self, builtin_configurable: bool) -> bool {
        match self.kind {
            MetadataKind::Builtin => !builtin_configurable,
            MetadataKind::Deleted => true,
            _ => !self.flags.configurable(),
        }
    }

    pub(crate) fn frozen(&self, builtin_configurable: bool) -> bool {
        self.sealed(builtin_configurable)
            && (self.kind != MetadataKind::Data || !self.flags.writable())
    }

    pub(crate) fn delete(&mut self, builtin_configurable: bool) -> bool {
        if !self.present() {
            return true;
        }
        if self.sealed(builtin_configurable) {
            return false;
        }
        *self = Self {
            kind: MetadataKind::Deleted,
            ..Self::BUILTIN
        };
        true
    }
}

/// Read-only inputs needed to resolve callable metadata.
pub(crate) struct FunctionMetadataContext<'a> {
    context: &'a ExecutionContext,
    pub(crate) gc_heap: &'a mut otter_gc::GcHeap,
    /// This callable instance's own-property bag (per-instance for
    /// closures, the template side-table bag for bare functions), or
    /// `None` when no expandos exist. Used to honour user overrides of
    /// the intrinsic `name` / `length` properties.
    owner_bag: Option<JsObject>,
    function_deleted_metadata: &'a HashSet<(u32, &'static str)>,
    /// Per-closure-instance deleted flags for (`name`, `length`).
    /// `Some` overrides the template-id-keyed global set — sibling
    /// closures of one template each carry their own deletions.
    owner_deleted: Option<(bool, bool)>,
}

/// Builtin metadata captured when `Function.prototype.bind` creates a wrapper.
pub(crate) struct BoundFunctionCreateMetadata<'a> {
    /// The target's name; the bound function's `name` is `"bound "`
    /// followed by it.
    pub(crate) target_name: std::borrow::Cow<'a, str>,
    /// Computed `length` value.
    pub(crate) length: NumberValue,
}

impl<'a> FunctionMetadataContext<'a> {
    /// Build a metadata lookup context.
    #[must_use]
    pub(crate) fn new(
        context: &'a ExecutionContext,
        gc_heap: &'a mut otter_gc::GcHeap,
        owner_bag: Option<JsObject>,
        function_deleted_metadata: &'a HashSet<(u32, &'static str)>,
    ) -> Self {
        Self {
            context,
            gc_heap,
            owner_bag,
            function_deleted_metadata,
            owner_deleted: None,
        }
    }

    /// Attach the owning closure instance's deleted-metadata flags.
    #[must_use]
    pub(crate) fn with_owner_deleted(mut self, owner_deleted: Option<(bool, bool)>) -> Self {
        self.owner_deleted = owner_deleted;
        self
    }

    /// Shared borrow of the heap. Use for reader-only paths.
    pub(crate) fn heap(&self) -> &otter_gc::GcHeap {
        &*self.gc_heap
    }
}

/// The caller has ruled out deletion and a stored override. Read the
/// source metadata directly without another lookup in the function bag.
pub(crate) fn ordinary_function_intrinsic_property(
    context: &ExecutionContext,
    heap: &mut otter_gc::GcHeap,
    function_id: u32,
    key: &str,
) -> Result<Value, VmError> {
    let owner = context
        .for_function(function_id)
        .map_err(|_| VmError::InvalidOperand)?;
    let function = owner.function(function_id).ok_or(VmError::InvalidOperand)?;
    match key {
        "name" => Ok(Value::string(JsString::from_str(
            intrinsic_name(&function.name),
            heap,
        )?)),
        "length" => Ok(Value::number(number_from_length_value(f64::from(
            function.length,
        )))),
        _ => Err(VmError::InvalidOperand),
    }
}

fn intrinsic_name(name: &str) -> &str {
    if is_anon_name_placeholder(name) {
        ""
    } else {
        name
    }
}

/// Return the own descriptor for a bound function metadata property.
#[must_use]
pub(crate) fn bound_own_property_descriptor(
    bound: &BoundFunction,
    heap: &otter_gc::GcHeap,
    key: &str,
) -> Option<PropertyDescriptor> {
    heap.read_payload(bound.inner, |body| {
        let slot = match key {
            "name" => &body.name_property,
            "length" => &body.length_property,
            _ => return object::get_own_descriptor(body.own_properties, heap, key),
        };
        slot.descriptor(|| {
            let value = if key == "name" {
                Value::string(body.builtin_name)
            } else {
                body.builtin_length
            };
            (value, true)
        })
    })
}

/// Return own string property keys in built-in creation order.
#[must_use]
pub(crate) fn bound_own_property_keys(
    bound: &BoundFunction,
    gc_heap: &otter_gc::GcHeap,
) -> Vec<String> {
    gc_heap.read_payload(bound.inner, |body| {
        let mut keys = Vec::new();
        if body.length_property.present() {
            keys.push("length".to_string());
        }
        if body.name_property.present() {
            keys.push("name".to_string());
        }
        keys.extend(object::with_properties(body.own_properties, gc_heap, |p| {
            p.keys()
                .filter(|key| *key != "name" && *key != "length")
                .map(|key| key.to_string())
                .collect::<Vec<_>>()
        }));
        keys
    })
}

/// Return enumerable own string property keys in built-in creation order.
#[must_use]
pub(crate) fn bound_enumerable_own_property_keys(
    bound: &BoundFunction,
    gc_heap: &otter_gc::GcHeap,
) -> Vec<String> {
    gc_heap.read_payload(bound.inner, |body| {
        let mut keys = Vec::new();
        if body.length_property.enumerable() {
            keys.push("length".to_string());
        }
        if body.name_property.enumerable() {
            keys.push("name".to_string());
        }
        keys.extend(object::with_properties(body.own_properties, gc_heap, |p| {
            p.enumerable_keys()
                .filter(|key| *key != "name" && *key != "length")
                .map(|key| key.to_string())
                .collect::<Vec<_>>()
        }));
        keys
    })
}

/// The bag holding a bound function's ordinary own properties and its
/// `[[Extensible]]` flag.
#[must_use]
pub(crate) fn bound_own_properties(bound: &BoundFunction, gc_heap: &otter_gc::GcHeap) -> JsObject {
    gc_heap.read_payload(bound.inner, |body| body.own_properties)
}

/// Define or redefine a bound function metadata property.
pub(crate) fn bound_define_own_property(
    bound: &BoundFunction,
    heap: &mut otter_gc::GcHeap,
    key: &str,
    descriptor: object::PartialPropertyDescriptor,
) -> Result<bool, otter_gc::OutOfMemory> {
    if key != "name" && key != "length" {
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let owner = scope.local(bound.inner, heap);
        let mut bag = owner.read(heap, |body| body.own_properties);
        return object::define_own_property_partial(&mut bag, heap, key, descriptor);
    }
    let descriptor = match bound_own_property_descriptor(bound, heap, key) {
        Some(current) => {
            let Some(merged) = object::validate_descriptor_partial(&current, &descriptor, heap)
            else {
                return Ok(false);
            };
            merged
        }
        None if object::is_extensible(bound_own_properties(bound, heap), heap) => {
            descriptor.complete_for_new_property()
        }
        None => return Ok(false),
    };
    heap.store_with(
        bound.inner,
        MetadataProperty::overridden(descriptor),
        key,
        |body, property, key| match key {
            "name" => body.name_property = property,
            "length" => body.length_property = property,
            _ => unreachable!("ordinary bound properties return before metadata update"),
        },
    );
    Ok(true)
}

/// Delete a configurable bound function metadata property.
pub(crate) fn bound_delete_own_property(
    bound: &BoundFunction,
    heap: &mut otter_gc::GcHeap,
    key: &str,
) -> Result<bool, otter_gc::OutOfMemory> {
    if key != "name" && key != "length" {
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let owner = scope.local(bound.inner, heap);
        let mut own_properties = owner.read(heap, |body| body.own_properties);
        return object::delete(&mut own_properties, heap, key);
    }
    Ok(heap.edit_current(bound.inner, key, |body, key| {
        let slot = match key {
            "name" => &mut body.name_property,
            "length" => &mut body.length_property,
            _ => unreachable!("ordinary bound properties return before metadata delete"),
        };
        slot.delete(true)
    }))
}

/// `true` for the compiler's internal anonymous-callable display
/// placeholders, whose observable `name` property is the empty string.
fn is_anon_name_placeholder(name: &str) -> bool {
    matches!(name, "<anonymous>" | "<arrow>" | "<class>")
}

/// `true` when `name` is a syntactically valid `IdentifierName` (§12.7).
fn is_identifier_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c == '$' || c == '_' || c.is_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '$' || c == '_' || c.is_alphanumeric())
}

/// `true` when `name` fits the §20.2.3.5 `NativeFunction` grammar's
/// optional `NativeFunctionAccessor PropertyName` slot: a bare
/// `IdentifierName`, an accessor form (`get flags` / `set __proto__`),
/// or a computed / symbol-derived name (`[Symbol.split]`). Internal
/// display placeholders and `bound `-prefixed names do not, so they are
/// omitted rather than emitted into an otherwise-unparseable source.
fn is_native_function_name(name: &str) -> bool {
    let property_name = name
        .strip_prefix("get ")
        .or_else(|| name.strip_prefix("set "))
        .unwrap_or(name);
    if is_identifier_name(property_name) {
        return true;
    }
    property_name.len() > 2 && property_name.starts_with('[') && property_name.ends_with(']')
}

/// Render a callable's `Function.prototype.toString` value (§20.2.3.5).
/// A user function / class carries its verbatim [[SourceText]], so its
/// definition source is returned exactly. Native functions, bound
/// functions, and any synthesized callable without source fall back to
/// the `NativeFunction` form; the optional name is emitted only when it
/// fits the grammar's `NativeFunctionAccessor PropertyName` slot,
/// keeping the result parseable.
pub(crate) fn callable_to_string(
    ctx: &mut FunctionMetadataContext<'_>,
    callee: &Value,
) -> Result<JsString, otter_gc::OutOfMemory> {
    // A class binding is a class-constructor wrapper; its [[SourceText]]
    // (the whole `class … {}`) lives on the inner constructor function.
    let resolved = match callee.as_class_constructor() {
        Some(class) => class.ctor(ctx.heap()),
        None => *callee,
    };
    if let Some(fid) = resolved.as_function().or_else(|| {
        resolved
            .as_closure(ctx.heap())
            .map(|c| c.cached_function_id)
    }) && let Ok(owner) = ctx.context.for_function(fid)
        && let Some(source) = owner.function_source_text(fid)
    {
        return if owner.sources().is_escaped() {
            JsString::from_key_spelling(source, ctx.gc_heap)
        } else {
            JsString::from_str(source, ctx.gc_heap)
        };
    }
    let display = callable_name(ctx, callee).unwrap_or_default();
    if is_native_function_name(&display) {
        JsString::from_str(
            &format!("function {display}() {{ [native code] }}"),
            ctx.gc_heap,
        )
    } else {
        JsString::from_str("function () { [native code] }", ctx.gc_heap)
    }
}

/// Compute bound-function metadata from spec-observable
/// `Get(target, "name")` / `Get(target, "length")` results.
#[must_use]
pub(crate) fn bound_create_metadata_from_values(
    target_name: &Value,
    target_length: &Value,
    bound_arg_count: usize,
    heap: &otter_gc::GcHeap,
) -> BoundFunctionCreateMetadata<'static> {
    let target_name = target_name
        .as_string(heap)
        .map(|s| s.to_lossy_string(heap))
        .unwrap_or_default();
    let target_len = target_length
        .as_number()
        .map(|n| to_integer_or_infinity(n.as_f64()))
        .unwrap_or(0.0);
    let length = (target_len - bound_arg_count as f64).max(0.0);
    BoundFunctionCreateMetadata {
        target_name: target_name.into(),
        length: number_from_length_value(length),
    }
}

/// §20.2.3.2 steps 3–6 for a closure whose `length` and `name` are still the
/// intrinsic own data properties of its function record: HasOwnProperty and
/// both Gets observe nothing, so the bound function's metadata comes straight
/// from that record. `None` when either was redefined or deleted.
#[must_use]
pub(crate) fn intrinsic_closure_bind_metadata<'a>(
    context: &'a ExecutionContext,
    heap: &otter_gc::GcHeap,
    closure: crate::closure::JsClosure,
    bound_arg_count: usize,
) -> Option<BoundFunctionCreateMetadata<'a>> {
    if closure.metadata_deleted(heap, "name") || closure.metadata_deleted(heap, "length") {
        return None;
    }
    if let Some(bag) = closure.own_props(heap)
        && ["name", "length"].iter().any(|key| {
            !matches!(
                object::lookup_own(bag, heap, key),
                object::PropertyLookup::Absent
            )
        })
    {
        return None;
    }
    let function_id = closure.cached_function_id;
    // A lazily compiled body keeps its call-visible name and length on the
    // declaring chunk's record.
    let (name, length): (std::borrow::Cow<'a, str>, u32) = match context.function(function_id) {
        Some(function) => (function.name.as_str().into(), u32::from(function.length)),
        None => {
            let owner = context.for_function(function_id).ok()?;
            let function = owner.function(function_id)?;
            (function.name.clone().into(), u32::from(function.length))
        }
    };
    let name = if is_anon_name_placeholder(&name) {
        std::borrow::Cow::Borrowed("")
    } else {
        name
    };
    let length = (f64::from(length) - bound_arg_count as f64).max(0.0);
    Some(BoundFunctionCreateMetadata {
        target_name: name,
        length: number_from_length_value(length),
    })
}

fn callable_name(ctx: &mut FunctionMetadataContext<'_>, callee: &Value) -> Result<String, VmError> {
    if let Some(fid) = callee
        .as_function()
        .or_else(|| callee.as_closure(ctx.heap()).map(|c| c.cached_function_id))
    {
        if let Some(value) = ordinary_function_user_property(ctx, fid, "name") {
            return Ok(value
                .as_string(ctx.heap())
                .map(|s| s.to_lossy_string(ctx.heap()))
                .unwrap_or_default());
        }
        if ordinary_function_metadata_deleted(ctx, fid, "name") {
            return Ok(String::new());
        }
        let owner = ctx
            .context
            .for_function(fid)
            .map_err(|_| VmError::InvalidOperand)?;
        let function = owner.function(fid).ok_or(VmError::InvalidOperand)?;
        // §15.2.5 / §15.4.5 — an anonymous function / arrow / class with
        // no NamedEvaluation context has a `name` of `""`. The compiler
        // records an internal `<…>` placeholder for diagnostics; surface
        // it as the empty string for the observable `name` property.
        return Ok(intrinsic_name(&function.name).to_owned());
    }
    if let Some(native) = callee.native_for_construct(ctx.gc_heap) {
        return match native.own_property_descriptor(ctx.gc_heap, "name") {
            Some(desc) => Ok(descriptor_value(&desc)
                .as_string(ctx.heap())
                .map(|s| s.to_lossy_string(ctx.heap()))
                .unwrap_or_default()),
            None => Ok(String::new()),
        };
    }
    if let Some(bound) = callee.as_bound_function() {
        return match bound_own_property_descriptor(&bound, ctx.gc_heap, "name") {
            Some(desc) => Ok(descriptor_value(&desc)
                .as_string(ctx.heap())
                .map(|s| s.to_lossy_string(ctx.heap()))
                .unwrap_or_default()),
            None => Ok(String::new()),
        };
    }
    if let Some(class) = callee.as_class_constructor() {
        return callable_name(ctx, &class.ctor(ctx.gc_heap));
    }
    Ok(String::new())
}

fn ordinary_function_user_property(
    ctx: &mut FunctionMetadataContext<'_>,
    function_id: u32,
    key: &str,
) -> Option<Value> {
    if ordinary_function_metadata_deleted(ctx, function_id, key) {
        return None;
    }
    let bag = ctx.owner_bag?;
    object::get_own(bag, ctx.gc_heap, key)
}

fn ordinary_function_metadata_deleted(
    ctx: &mut FunctionMetadataContext<'_>,
    function_id: u32,
    key: &str,
) -> bool {
    let Some(key) = ordinary_function_metadata_key(key) else {
        return false;
    };
    if let Some((name_deleted, length_deleted)) = ctx.owner_deleted {
        return match key {
            "name" => name_deleted,
            _ => length_deleted,
        };
    }
    ctx.function_deleted_metadata.contains(&(function_id, key))
}

pub(crate) fn ordinary_function_metadata_key(key: &str) -> Option<&'static str> {
    match key {
        "name" => Some("name"),
        "length" => Some("length"),
        _ => None,
    }
}

fn descriptor_value(desc: &PropertyDescriptor) -> Value {
    match &desc.kind {
        DescriptorKind::Data { value } => *value,
        DescriptorKind::Accessor { .. } => Value::undefined(),
    }
}

fn number_from_length_value(value: f64) -> NumberValue {
    NumberValue::from_f64(value)
}

fn to_integer_or_infinity(value: f64) -> f64 {
    if value.is_nan() || value == 0.0 {
        0.0
    } else if value.is_infinite() {
        value
    } else {
        value.trunc()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_gc::trace::ImageScalar;

    #[test]
    fn metadata_image_preserves_accessors_and_deletion_clears_both_slots() {
        const { assert!(size_of::<MetadataProperty>() == 24) };
        let mut prop = MetadataProperty::overridden(PropertyDescriptor {
            kind: DescriptorKind::Accessor {
                getter: None,
                setter: Some(Value::function(17)),
            },
            flags: object::PropertyFlags::new(false, true, true),
        });
        let mut bytes = [0; size_of::<MetadataProperty>()];
        prop.write_image_scalar(&mut bytes);
        assert!(prop.enumerable());
        let descriptor = prop.descriptor(|| unreachable!()).unwrap();
        let DescriptorKind::Accessor { getter, setter } = descriptor.kind else {
            panic!()
        };
        assert!(getter.is_none());
        assert_eq!(setter.unwrap().as_function(), Some(17));
        let mut ids = Vec::new();
        prop.visit_function_ids(&mut |id| ids.push(id));
        assert_eq!(ids, [17]);
        assert!(prop.delete(false));
        assert!(!prop.present());
        assert!(!prop.enumerable());
        assert!(prop.descriptor(|| unreachable!()).is_none());
        assert!(prop.first.is_hole() && prop.second.is_hole());
        let mut deleted = [0; size_of::<MetadataProperty>()];
        prop.write_image_scalar(&mut deleted);
        assert_ne!(bytes, deleted);
        assert_eq!(&bytes[18..], &[0; 6]);
    }

    #[test]
    fn sealed_data_and_builtin_metadata_obey_their_own_flags() {
        let mut builtin = MetadataProperty::BUILTIN;
        assert!(!builtin.delete(false));
        assert!(builtin.frozen(false));
        assert!(builtin.delete(true));
        let mut data = MetadataProperty::overridden(PropertyDescriptor::data(
            Value::null(),
            true,
            false,
            false,
        ));
        assert!(data.sealed(true));
        assert!(!data.frozen(true));
        assert!(!data.delete(true));
        assert!(
            matches!(data.descriptor(|| unreachable!()).unwrap().kind, DescriptorKind::Data { value } if value.is_null())
        );
    }
}
