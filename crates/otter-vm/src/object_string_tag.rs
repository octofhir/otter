//! Built-in Object string tags and their canonical spellings.
//!
//! # Contents
//! - Classify a receiver before reading its observable `@@toStringTag`.
//! - Intern the immutable default result once per isolate when JS needs it.
//!
//! # Invariants
//! The spelling has no dependencies after classification. Observable tag
//! lookups remain with the caller. The atom cache contains scalar IDs;
//! the isolate's interned string table owns and traces their values.
//!
//! # See also
//! - `crate::conversion_protocol` proves the default conversion path.

use crate::property_atom::AtomId;
use crate::{Interpreter, Value, VmError};

#[derive(Clone, Copy)]
pub(crate) enum BuiltinTag {
    Object,
    Array,
    Function,
    String,
    Number,
    Boolean,
    Arguments,
    Error,
    Date,
    RegExp,
    Undefined,
    Null,
}

pub(crate) const BUILTIN_TAG_COUNT: usize = BuiltinTag::Null as usize + 1;

impl BuiltinTag {
    pub(crate) const fn spelling(self) -> &'static str {
        match self {
            Self::Object => "[object Object]",
            Self::Array => "[object Array]",
            Self::Function => "[object Function]",
            Self::String => "[object String]",
            Self::Number => "[object Number]",
            Self::Boolean => "[object Boolean]",
            Self::Arguments => "[object Arguments]",
            Self::Error => "[object Error]",
            Self::Date => "[object Date]",
            Self::RegExp => "[object RegExp]",
            Self::Undefined => "[object Undefined]",
            Self::Null => "[object Null]",
        }
    }
}

impl Interpreter {
    pub(crate) fn builtin_tag_string(&mut self, tag: BuiltinTag) -> Result<Value, VmError> {
        let index = tag as usize;
        let atom = self.builtin_tag_atoms[index];
        if atom != AtomId::NONE
            && let Some(handle) =
                crate::isolate_names::IsolateNames::of(&self.gc_heap).key_string(atom)
        {
            return Ok(Value::string_gc(handle));
        }
        let (handle, atom) = crate::object::shape_interner::ShapeInterner::intern_key_with_roots(
            &mut self.gc_heap,
            crate::property_atom::AtomizedPropertyKey::new(
                crate::property_atom::PropertyAtom::new(atom),
                tag.spelling(),
            ),
            &mut |_| {},
        )?;
        self.builtin_tag_atoms[index] = atom;
        Ok(Value::string_gc(handle))
    }
}

/// §20.1.3.6 builtinTag classification shared by ordinary string conversion
/// and its proven non-observable form. Canonical IsArray validates Proxy
/// targets before any observable tag getter; other tags read only the
/// receiver's own internal slots or callable identity.
pub(crate) fn builtin_tag(v: Value, interp: &Interpreter) -> Result<BuiltinTag, VmError> {
    if v.is_undefined() || v.is_hole() {
        return Ok(BuiltinTag::Undefined);
    }
    if v.is_null() {
        return Ok(BuiltinTag::Null);
    }
    if v.is_boolean() {
        return Ok(BuiltinTag::Boolean);
    }
    if v.is_number() {
        return Ok(BuiltinTag::Number);
    }
    if v.is_string() {
        return Ok(BuiltinTag::String);
    }
    if interp.is_array(&v)? {
        return Ok(BuiltinTag::Array);
    }
    if crate::abstract_ops::is_callable_in_heap(&v, interp.gc_heap()) {
        return Ok(BuiltinTag::Function);
    }
    if v.is_regexp() {
        return Ok(BuiltinTag::RegExp);
    }
    if let Some(obj) = v.as_object() {
        if crate::object::is_arguments_object(obj, interp.gc_heap()) {
            return Ok(BuiltinTag::Arguments);
        }
        if crate::object::boolean_data(obj, interp.gc_heap()).is_some() {
            return Ok(BuiltinTag::Boolean);
        }
        if crate::object::number_data(obj, interp.gc_heap()).is_some() {
            return Ok(BuiltinTag::Number);
        }
        if crate::object::string_data(obj, interp.gc_heap()).is_some() {
            return Ok(BuiltinTag::String);
        }
        if crate::object::date_data(obj, interp.gc_heap()).is_some() {
            return Ok(BuiltinTag::Date);
        }
        if object_has_error_data_value(obj, interp) {
            return Ok(BuiltinTag::Error);
        }
    }
    Ok(BuiltinTag::Object)
}

/// Walk `obj`'s `[[Prototype]]` chain and return `true` when any
/// realm error prototype is reached. Used as a substitute for the
/// spec's `[[ErrorData]]` internal slot, which Otter does not carry
/// on ordinary object instances.
pub(crate) fn object_has_error_data_value(
    obj: crate::object::JsObject,
    interp: &crate::Interpreter,
) -> bool {
    use crate::ErrorKind;
    let heap = interp.gc_heap();
    let registry = interp.error_classes();
    // §20.5.3 "The Error prototype object does not have an
    // `[[ErrorData]]` internal slot." Treat any of the realm error
    // prototypes as ordinary objects when probed directly — only
    // their (transitive) descendants carry the slot.
    let kinds = ErrorKind::all();
    for &kind in kinds {
        if registry.prototype(kind) == obj {
            return false;
        }
    }
    let mut current = crate::object::prototype(obj, heap);
    let mut hops = 0;
    while let Some(o) = current {
        if hops >= crate::object::PROTO_CHAIN_HARD_CAP {
            return false;
        }
        hops += 1;
        for &kind in kinds {
            if registry.prototype(kind) == o {
                return true;
            }
        }
        current = crate::object::prototype(o, heap);
    }
    false
}
