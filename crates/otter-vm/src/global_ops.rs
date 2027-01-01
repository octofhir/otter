//! Global binding opcode helpers.
//!
//! These are fixed-width global environment reads and writes that dispatch
//! directly from executable operands.
//!
//! # Contents
//! - Value-level kernels used by [crate::binding_dispatch::BindingSite].
//! - [GlobalBindingCache] resolves a name to one lexical or object slot.
//! - Noncollecting identifier probes for reads, existence and assignment. [GlobalLoadMiss]
//!   retains only source coordinates until the caller publishes its stack.
//! - Named global-environment lookup shared by `typeof` and scoped host reads.
//! - Global declarations reuse the own slot within a single operation.
//! - Global initialization, assignment, and deletion helpers.
//!
//! # Invariants
//! - Each global operation resolves the linked source function's realm.
//!   The active or parked RealmState retains that realm's global and lexicals;
//!   disposed sources never substitute another realm's ambient global.
//! - Lexical ordinals are stable across append and relocation. Caches hold no
//!   GC values. A store reads the current mutability and TDZ from the record.
//! - A global-object slot cache is valid only while the object's hidden-class
//!   identity matches and no later global lexical declaration shadows it.
//! - Missing throwing lookups surface as `UndefinedIdentifier` so the normal
//!   error path can synthesize a `ReferenceError`.
//! - Identifier assignment follows [[Set]]. A global var definition considers
//!   only own bindings and calls an own setter with the global receiver.
//!   A missing declaration never inherits a prototype setter.
//! - Bindings a sloppy direct eval creates live in context eval extensions and
//!   resolve through the `Lookup*` family in [`crate::context_ops`], which
//!   falls back to these global-record helpers.
//!
//! # See also
//! - [`crate::executable`]
//! - [`crate::object`]

#![forbid(unsafe_code)]

use crate::gc_trace::RootCell;
use crate::native_abi::CommittedValueError;
use otter_bytecode::opcode_schema::BindingMissing;
use smallvec::SmallVec;

use crate::{
    ExecutionContext, Interpreter, Value, VmError, VmPropertyKey,
    activation_stack::ActivationStack, object,
};

/// One probe covers both global environment records. An unusually large
/// lexical table still resolves by name beyond the cacheable ordinal range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GlobalSlot {
    Lexical(u16),
    Object(u16),
}

const _: () = assert!(size_of::<GlobalSlot>() == 4);

#[derive(Default)]
pub(crate) struct GlobalBindingCache {
    shape_id: Option<object::ShapeId>,
    slots: rustc_hash::FxHashMap<(u32, u32), GlobalSlot>,
}

impl GlobalBindingCache {
    #[inline]
    pub(crate) fn get(&self, site: (u32, u32)) -> Option<GlobalSlot> {
        self.slots.get(&site).copied()
    }

    pub(crate) fn record_lexical(&mut self, site: (u32, u32), ordinal: usize) {
        if let Ok(slot) = u16::try_from(ordinal) {
            self.slots.insert(site, GlobalSlot::Lexical(slot));
        }
    }

    fn forget_object_slots(&mut self) {
        if self.shape_id.take().is_some() {
            self.slots
                .retain(|_, slot| matches!(slot, GlobalSlot::Lexical(_)));
        }
    }

    pub(crate) fn record_object(&mut self, site: (u32, u32), shape_id: object::ShapeId, slot: u16) {
        if self.shape_id != Some(shape_id) {
            self.forget_object_slots();
            self.shape_id = Some(shape_id);
        }
        self.slots.insert(site, GlobalSlot::Object(slot));
    }

    #[cfg(test)]
    pub(crate) fn object(&self, site: (u32, u32)) -> Option<(object::ShapeId, u16)> {
        match self.get(site)? {
            GlobalSlot::Object(slot) => Some((self.shape_id?, slot)),
            _ => None,
        }
    }

    pub(crate) fn retain_functions(&mut self, keep: impl Fn(&u32) -> bool) {
        self.slots.retain(|(id, _), _| keep(id));
    }

    #[cfg(test)]
    pub(crate) fn keys(&self) -> impl Iterator<Item = &(u32, u32)> {
        self.slots.keys()
    }
}

/// An unresolved global read. The caller supplies the missing-name policy
/// only on a miss and keeps the same realm active until resolution. No moving
/// value crosses the transition to a published frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GlobalLoadMiss {
    site: (u32, u32),
    foreign: Option<u32>,
}

impl GlobalLoadMiss {
    pub(crate) fn resolve(
        self,
        vm: &mut Interpreter,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        missing: BindingMissing,
    ) -> Result<Value, CommittedValueError> {
        let (function_id, name_idx) = self.site;
        if let Some(realm_id) = self.foreign {
            return vm
                .with_host_realm_id(realm_id, |interp| {
                    Ok(interp.load_global_identifier(
                        stack,
                        context,
                        function_id,
                        name_idx,
                        missing,
                    ))
                })
                .map_err(CommittedValueError::Fatal)?;
        }
        let name = context
            .string_constant_str_for_function(function_id, name_idx)
            .ok_or(VmError::InvalidOperand)
            .map_err(CommittedValueError::Fatal)?;
        // Includes named TDZ errors for a cached but uninitialized cell.
        vm.load_global_binding_name(Some(context), stack, name, missing, Some(self.site))
    }
}

impl Interpreter {
    /// A hit is valid only in the realm owning this linked function. The
    /// property bank may have changed independently of the lexical record.
    #[inline]
    fn global_slot(&self, function_id: u32, name_idx: u32) -> Result<GlobalSlot, GlobalLoadMiss> {
        let site = (function_id, name_idx);
        let foreign = self.foreign_function_realm(function_id);
        let miss = GlobalLoadMiss { site, foreign };
        if foreign.is_some() {
            return Err(miss);
        }
        let realm = &self.cached_roots().realm;
        let slot = realm.global_bindings.get(site).ok_or(miss)?;
        if matches!(slot, GlobalSlot::Object(_))
            && Some(object::shape_id(realm.global_this.get(), &self.gc_heap))
                != realm.global_bindings.shape_id
        {
            return Err(miss);
        }
        Ok(slot)
    }

    /// A TDZ cell is present but must still produce the named read error.
    #[inline]
    pub(crate) fn probe_global_identifier(
        &self,
        function_id: u32,
        name_idx: u32,
    ) -> Result<Value, GlobalLoadMiss> {
        match self.global_slot(function_id, name_idx)? {
            GlobalSlot::Lexical(index) => {
                let (cell, _) = &self.global_lexicals()[usize::from(index)];
                let value = crate::read_upvalue(&self.gc_heap, cell.get());
                if value.is_hole() {
                    return Err(GlobalLoadMiss {
                        site: (function_id, name_idx),
                        foreign: None,
                    });
                }
                Ok(value)
            }
            GlobalSlot::Object(slot) => Ok(object::data_value_at(
                self.global_this(),
                &self.gc_heap,
                u32::from(slot),
            )),
        }
    }

    /// Existence does not fetch a value, including from an uninitialized cell.
    #[inline]
    pub(crate) fn cached_global_exists(&self, function_id: u32, name_idx: u32) -> bool {
        self.global_slot(function_id, name_idx).is_ok()
    }

    /// Mutable and initialized declarative bindings can commit in the
    /// register loop. Object record stores always use the full Set operation.
    #[inline]
    pub(crate) fn try_store_global_lexical(
        &mut self,
        function_id: u32,
        name_idx: u32,
        value: Value,
    ) -> bool {
        let Some(GlobalSlot::Lexical(index)) = self
            .cached_roots()
            .realm
            .global_bindings
            .get((function_id, name_idx))
        else {
            return false;
        };
        if self.foreign_function_realm(function_id).is_some() {
            return false;
        }
        let (cell, is_const) = &self.global_lexicals()[usize::from(index)];
        let cell = cell.get();
        if *is_const || crate::read_upvalue(&self.gc_heap, cell).is_hole() {
            return false;
        }
        crate::store_upvalue(&mut self.gc_heap, cell, value);
        true
    }

    /// The binding kernel already owns a published stack, so it can
    /// resolve a miss immediately.
    pub(crate) fn load_global_identifier(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        name_idx: u32,
        missing: BindingMissing,
    ) -> Result<Value, CommittedValueError> {
        self.probe_global_identifier(function_id, name_idx)
            .or_else(|miss| miss.resolve(self, context, stack, missing))
    }

    /// Read one named global binding through the active realm's environment.
    /// Only `typeof` suppresses an unresolvable name; every resolved lexical
    /// TDZ or collecting getter keeps its ordinary abrupt completion. A cached
    /// bytecode identifier site retains the existing stable-cell/own-slot proof.
    pub(crate) fn load_global_binding_name(
        &mut self,
        context: Option<&ExecutionContext>,
        stack: &mut ActivationStack,
        name: &str,
        missing: BindingMissing,
        cache_site: Option<(u32, u32)>,
    ) -> Result<Value, CommittedValueError> {
        if let Some((index, _, (cell, _))) = self.global_lexicals().get_full(name) {
            let cell = cell.get();
            let value = crate::read_upvalue(&self.gc_heap, cell);
            if value.is_hole() {
                return Err(CommittedValueError::JavaScript(self.err_this_uninit(
                    (format!("Cannot access '{name}' before initialization")).into(),
                )));
            }
            if let Some(site) = cache_site {
                self.cached_roots_mut()
                    .realm
                    .global_bindings
                    .record_lexical(site, index);
            }
            return Ok(value);
        }
        // A resolved own property has identical semantics for both reads.
        // Never cache absence or a getter result. An accessor can delete
        // itself before the next read of the same constant.
        let (own_hit, own_lookup) =
            object::lookup_own_slot(self.global_this(), &self.gc_heap, name);
        let getter = match own_lookup {
            object::PropertyLookup::Data { value, .. } => {
                if let (Some(site), Some(hit)) = (cache_site, own_hit) {
                    self.cached_roots_mut().realm.global_bindings.record_object(
                        site,
                        hit.shape_id,
                        hit.slot,
                    );
                }
                return Ok(value);
            }
            object::PropertyLookup::Accessor { getter, .. } => match getter {
                Some(getter) if crate::abstract_ops::is_callable(&getter) => getter,
                _ => return Ok(Value::undefined()),
            },
            object::PropertyLookup::Absent => {
                let key = VmPropertyKey::String(name);
                if missing == BindingMissing::Throw
                    && !self.ordinary_has_property_value(
                        stack,
                        context,
                        Value::object(self.global_this()),
                        &key,
                        0,
                    )?
                {
                    return Err(CommittedValueError::JavaScript(
                        self.err_undefined_ident(name.to_owned().into()),
                    ));
                }
                // A proxy on the prototype chain may have collected in HasProperty.
                let receiver = Value::object(self.global_this());
                return self.get_value(stack, context, receiver, &key);
            }
        };
        let receiver = Value::object(self.global_this());
        self.run_callable_sync_rooted(stack, context, &getter, receiver, SmallVec::new())
            .map_err(CommittedValueError::completed_call)
    }

    pub(crate) fn define_global_var_value(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        function_id: u32,
        name_idx: u32,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        let name = context
            .string_constant_str_for_function(function_id, name_idx)
            .ok_or(VmError::InvalidOperand)
            .map_err(CommittedValueError::Fatal)?;
        // §9.1.1.4.18 SetMutableBinding shape — an existing own
        // property keeps its attributes (enumerability,
        // configurability) and only receives the new value; a
        // non-writable existing property silently absorbs the write
        // in sloppy mode. Only an absent property is defined fresh.
        let key = self.atomized_key(name);
        let global = self.global_this();
        if let Some((outcome, slot)) = object::own_assignment(global, &self.gc_heap, key) {
            return match outcome {
                object::SetOutcome::AssignData => {
                    object::write_resolved_data(global, &mut self.gc_heap, key, slot, value);
                    Ok(())
                }
                object::SetOutcome::InvokeSetter { setter } => self.invoke_property_setter(
                    stack,
                    context,
                    setter,
                    Value::object(global),
                    value,
                ),
                object::SetOutcome::Reject { .. } => Ok(()),
                object::SetOutcome::ExoticParent { .. } => {
                    unreachable!("own binding has no prototype walk")
                }
            };
        }
        let descriptor = object::PartialPropertyDescriptor {
            value: Some(value),
            writable: Some(true),
            enumerable: Some(true),
            configurable: Some(true),
            ..Default::default()
        };
        if !object::define_at(
            &mut self.global_this(),
            &mut self.gc_heap,
            name,
            descriptor,
            key.atom().id(),
            None,
        )
        .map_err(|error| CommittedValueError::JavaScript(error.into()))?
        {
            return Err(CommittedValueError::JavaScript(
                self.err_type((format!("Cannot declare global var '{name}'")).into()),
            ));
        }
        Ok(())
    }

    /// §9.1.1.4.17 CreateGlobalVarBinding — define `name` as a
    /// writable / enumerable / configurable `undefined` data property
    /// when absent; an existing own property is left untouched.
    pub(crate) fn declare_global_var_value(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        name_idx: u32,
        configurable: bool,
    ) -> Result<(), VmError> {
        let name = context
            .string_constant_str_for_function(function_id, name_idx)
            .ok_or(VmError::InvalidOperand)?;
        self.check_global_lexical_collision(name)?;
        let key = self.atomized_key(name);
        if self.own_property_slot(self.global_this(), key).is_none() {
            let descriptor = object::PartialPropertyDescriptor {
                value: Some(Value::undefined()),
                writable: Some(true),
                enumerable: Some(true),
                configurable: Some(configurable),
                ..Default::default()
            };
            // §9.1.1.4.15/16 CanDeclareGlobalVar — a non-extensible
            // global object cannot accept the new binding.
            if !object::define_at(
                &mut self.global_this(),
                &mut self.gc_heap,
                name,
                descriptor,
                key.atom().id(),
                None,
            )? {
                return Err(
                    self.err_type((format!("Cannot declare global variable '{name}'")).into())
                );
            }
        }
        Ok(())
    }

    /// `Op::DefineGlobalFunction` — §9.1.1.4.18
    /// CreateGlobalFunctionBinding: absent / configurable existing
    /// own properties are redefined as `{value, writable: true,
    /// enumerable: true, configurable: deletable}`; a
    /// non-configurable existing property must be a writable +
    /// enumerable data property (§9.1.1.4.16 CanDeclareGlobalFunction)
    /// and only receives the new value.
    pub(crate) fn define_global_function_value(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        name_idx: u32,
        value: Value,
        deletable: bool,
    ) -> Result<(), VmError> {
        let name = context
            .string_constant_str_for_function(function_id, name_idx)
            .ok_or(VmError::InvalidOperand)?;
        let key = self.atomized_key(name);
        let slot = self.global_function_slot(key)?;
        let descriptor = object::PartialPropertyDescriptor {
            value: Some(value),
            writable: Some(true),
            enumerable: Some(true),
            configurable: Some(deletable && slot.is_none_or(|slot| slot.flags.configurable())),
            ..Default::default()
        };
        if !object::define_at(
            &mut self.global_this(),
            &mut self.gc_heap,
            name,
            descriptor,
            key.atom().id(),
            slot,
        )? {
            return Err(self.err_type((format!("Cannot declare global function '{name}'")).into()));
        }
        Ok(())
    }

    /// §19.2.1.3 step 5 and §16.1.7 reject existing lexical names before
    /// consulting global object properties.
    fn check_global_lexical_collision(&self, name: &str) -> Result<(), VmError> {
        if self.global_lexicals().contains_key(name) {
            return Err(
                self.err_syntax(format!("Identifier '{name}' has already been declared").into())
            );
        }
        Ok(())
    }

    /// §9.1.1.4.16 CanDeclareGlobalFunction. Declaration validation and
    /// binding creation are separate operations. Never cache the slot across them.
    fn global_function_slot(
        &self,
        key: crate::property_atom::AtomizedPropertyKey<'_>,
    ) -> Result<Option<object::shape_body::ShapeSlot>, VmError> {
        let slot = self.own_property_slot(self.global_this(), key);
        if let Some(slot) = slot
            && !slot.flags.configurable()
            && (slot.is_accessor || !slot.flags.writable() || !slot.flags.enumerable())
        {
            return Err(
                self.err_type(format!("Cannot declare global function '{}'", key.name()).into())
            );
        }
        Ok(slot)
    }

    /// §9.1.1.4.14 HasRestrictedGlobalProperty. A configurable own property
    /// may be shadowed and needs an epoch change once the binding is installed.
    fn check_global_lexical_declaration(&self, name: &str) -> Result<bool, VmError> {
        self.check_global_lexical_collision(name)?;
        let Some(slot) = self.own_property_slot(self.global_this(), self.atomized_key(name)) else {
            return Ok(false);
        };
        if !slot.flags.configurable() {
            return Err(
                self.err_syntax(format!("Identifier '{name}' has already been declared").into())
            );
        }
        Ok(true)
    }

    /// `Op::DeclareGlobalLex` — §9.1.1.4 CreateMutableBinding /
    /// CreateImmutableBinding on the global declarative record, with
    /// the §16.1.7 step 4–5 redeclaration / restricted-property
    /// validation.
    pub(crate) fn declare_global_lex_value(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        name_idx: u32,
        is_const: bool,
    ) -> Result<(), VmError> {
        let name = context
            .string_constant_str_for_function(function_id, name_idx)
            .ok_or(VmError::InvalidOperand)?;
        let shadowed = self.check_global_lexical_declaration(name)?;
        let cell = crate::alloc_upvalue(&mut self.gc_heap, Value::hole())?;
        self.global_lexicals_mut()
            .insert(name.into(), (RootCell::new(cell), is_const));
        // Generated code reads a global-object property only while it is an
        // own property: a lexical that shadows none invalidates no such read.
        if shadowed {
            self.bump_global_lexical_epoch();
            crate::object::invalidate_dictionary_layout_proof(self.global_this(), &self.gc_heap);
        }
        // An earlier shape may return after a deletion and redefinition.
        self.cached_roots_mut()
            .realm
            .global_bindings
            .forget_object_slots();
        Ok(())
    }

    /// `Op::ValidateGlobalDecl` — §16.1.7 steps 1–12 / §19.2.1.3
    /// steps 5–11: validate one declared name against the global
    /// environment before any binding is created.
    pub(crate) fn validate_global_decl_value(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        name_idx: u32,
        kind: i32,
    ) -> Result<(), VmError> {
        let name = context
            .string_constant_str_for_function(function_id, name_idx)
            .ok_or(VmError::InvalidOperand)?;
        match kind {
            0 => {
                self.check_global_lexical_declaration(name)?;
            }
            1 => self.check_global_lexical_collision(name)?,
            _ => {
                self.check_global_lexical_collision(name)?;
                self.global_function_slot(self.atomized_key(name))?;
            }
        }
        Ok(())
    }

    /// `Op::InitGlobalLex` — §9.1.1.4 InitializeBinding on the
    /// global declarative record.
    pub(crate) fn init_global_lex_value(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        name_idx: u32,
        value: Value,
    ) -> Result<(), VmError> {
        let name = context
            .string_constant_str_for_function(function_id, name_idx)
            .ok_or(VmError::InvalidOperand)?;
        let cell = self
            .global_lexicals()
            .get(name)
            .map(|(cell, _)| cell.get())
            .ok_or(VmError::InvalidOperand)?;
        crate::store_upvalue(&mut self.gc_heap, cell, value);
        Ok(())
    }

    /// `Op::GlobalBindingExists` — snapshot whether the global
    /// environment can currently resolve `name` (script lexicals, then
    /// the global object including its prototype chain).
    pub(crate) fn global_binding_exists_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        function_id: u32,
        name_idx: u32,
    ) -> Result<Value, CommittedValueError> {
        if let Some(realm_id) = self.foreign_function_realm(function_id) {
            return self
                .with_host_realm_id(realm_id, |interp| {
                    Ok(interp.global_binding_exists_value(stack, context, function_id, name_idx))
                })
                .map_err(CommittedValueError::Fatal)?;
        }
        let name = context
            .string_constant_str_for_function(function_id, name_idx)
            .ok_or(VmError::InvalidOperand)
            .map_err(CommittedValueError::Fatal)?;
        if self.global_lexicals().contains_key(name)
            || object::get_own_descriptor(self.global_this(), &self.gc_heap, name).is_some()
        {
            return Ok(Value::boolean(true));
        }
        // §9.1.1.4.1 HasBinding is HasProperty(globalObject, N), so a
        // proxy standing in as the global's prototype answers through
        // its `has` trap — the non-reentrant chain walk cannot.
        let receiver = Value::object(self.global_this());
        let key = VmPropertyKey::String(name);
        let exists = self.ordinary_has_property_value(stack, Some(context), receiver, &key, 0)?;
        Ok(Value::boolean(exists))
    }

    /// `Op::StoreGlobalChecked` — §6.2.5.6 PutValue over a strict
    /// unresolvable reference: the ReferenceError keys off the
    /// existence snapshot taken BEFORE the RHS ran, so a RHS side
    /// effect creating the property does not legitimize the store.
    pub(crate) fn store_global_checked_value(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        function_id: u32,
        value: Value,
        name_idx: u32,
        existed: bool,
    ) -> Result<(), CommittedValueError> {
        if let Some(realm_id) = self.foreign_function_realm(function_id) {
            return self
                .with_host_realm_id(realm_id, |interp| {
                    Ok(interp.store_global_checked_value(
                        context,
                        stack,
                        function_id,
                        value,
                        name_idx,
                        existed,
                    ))
                })
                .map_err(CommittedValueError::Fatal)?;
        }
        if !existed {
            let name = context
                .string_constant_str_for_function(function_id, name_idx)
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?;
            return Err(CommittedValueError::JavaScript(
                self.err_undefined_ident((name.to_string()).into()),
            ));
        }
        self.store_global_binding_value(context, stack, function_id, value, name_idx, true)
    }

    /// `Op::StoreGlobalBinding` — §9.1.1.4 global-environment
    /// SetMutableBinding: declarative record first, then the object
    /// record.
    pub(crate) fn store_global_binding_value(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        function_id: u32,
        value: Value,
        name_idx: u32,
        strict: bool,
    ) -> Result<(), CommittedValueError> {
        if let Some(realm_id) = self.foreign_function_realm(function_id) {
            return self
                .with_host_realm_id(realm_id, |interp| {
                    Ok(interp.store_global_binding_value(
                        context,
                        stack,
                        function_id,
                        value,
                        name_idx,
                        strict,
                    ))
                })
                .map_err(CommittedValueError::Fatal)?;
        }
        let name = context
            .string_constant_str_for_function(function_id, name_idx)
            .ok_or(VmError::InvalidOperand)
            .map_err(CommittedValueError::Fatal)?;
        if let Some((index, _, (cell, is_const))) = self.global_lexicals().get_full(name) {
            let cell = cell.get();
            if *is_const {
                return Err(CommittedValueError::JavaScript(self.err_type(
                    (format!("Assignment to constant variable `{name}`")).into(),
                )));
            }
            if crate::read_upvalue(&self.gc_heap, cell).is_hole() {
                return Err(CommittedValueError::JavaScript(self.err_this_uninit(
                    (format!("Cannot access '{name}' before initialization")).into(),
                )));
            }
            self.cached_roots_mut()
                .realm
                .global_bindings
                .record_lexical((function_id, name_idx), index);
            crate::store_upvalue(&mut self.gc_heap, cell, value);
            return Ok(());
        }
        let receiver = Value::object(self.global_this());
        let key = VmPropertyKey::String(name);
        // §9.1.1.4.18 object-record SetMutableBinding — strict mode
        // rejects writes to a binding that does not exist. Existence is
        // §9.1.1.4.1 HasBinding, i.e. HasProperty on the global object,
        // so a proxy standing in as its prototype answers through the
        // `has` trap.
        if strict
            && object::get_own_descriptor(self.global_this(), &self.gc_heap, name).is_none()
            && !self.ordinary_has_property_value(stack, Some(context), receiver, &key, 0)?
        {
            return Err(CommittedValueError::JavaScript(
                self.err_undefined_ident((name.to_string()).into()),
            ));
        }
        if !self.ordinary_set_data_value(stack, context, receiver, &key, value, receiver, 0)?
            && strict
        {
            return Err(CommittedValueError::JavaScript(
                self.err_type((format!("Cannot assign to property '{name}'")).into()),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_object_cache_replaces_all_slots_before_changing_shape() {
        let mut cache = GlobalBindingCache::default();
        let initial = object::ShapeId::for_test(1);
        let replacement = object::ShapeId::for_test(2);
        cache.record_lexical((2, 2), 3);
        cache.record_lexical((2, 4), usize::from(u16::MAX) + 1);
        assert_eq!(cache.get((2, 4)), None);
        cache.record_object((0, 1), initial, 7);
        cache.record_object((2, 3), initial, 8);
        assert_eq!(cache.object((0, 1)), Some((initial, 7)));
        assert_eq!(cache.object((2, 3)), Some((initial, 8)));

        // A miss at a previously unseen site may install the new shape
        // before the next probe at either old site.
        cache.record_object((4, 5), replacement, 7);
        assert_eq!(cache.object((0, 1)), None);
        assert_eq!(cache.object((2, 3)), None);
        assert_eq!(cache.object((4, 5)), Some((replacement, 7)));
        assert_eq!(cache.get((2, 2)), Some(GlobalSlot::Lexical(3)));
    }
}
