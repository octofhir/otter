//! Real `Intl.<Kind>` constructors + prototype method installation.
//!
//! Each `Intl.*` instance is a [`crate::Value::Intl`] exotic with no
//! own-property storage. Method calls resolve through §7.3.11
//! `GetMethod` + §7.3.14 `Call`: `resolve_get` walks the
//! instance's kind prototype (installed here on
//! `Intl.<Kind>.prototype`) to that kind's own [`NativeCtx`] native.
//!
//! # Contents
//! - [`intl_host`] — `install_on` resolver returning the `Intl`
//!   namespace object the per-kind constructors bind on.
//! - [`install`] — builds the `Intl` namespace then installs the eight
//!   `couch!`-generated constructors, each prototype method pointing at
//!   that kind's own [`NativeCtx`] native.
//!
//! # Invariants
//! - The `Intl` namespace must be installed before any
//!   `Intl.<Kind>` constructor, because each constructor's `couch!`
//!   `install_on` resolver reads it back off `globalThis`.
//! - `Intl.Collator` / `Intl.NumberFormat` / `Intl.DateTimeFormat`
//!   are callable without `new` (legacy normative-optional, ECMA-402
//!   §10/§11/§12); the remaining five throw a `TypeError` when
//!   `NewTarget` is `undefined`.
//!
//! # See also
//! - <https://tc39.es/ecma402/>

use crate::ValueWindow;
use crate::heap_read::RootCurrent as _;
use crate::intl::payload::IntlKind;
use crate::js_surface::{Attr, JsSurfaceError, NamespaceBuilder, NamespaceSpec};
use crate::object::{self, JsObject};
use crate::{NativeCtx, NativeError, Value};
use otter_gc::raw::LocalTransfer as _;

/// `install_on` resolver for the per-kind constructors: returns the
/// `Intl` namespace object the constructor binds on.
pub fn intl_host(global: JsObject, heap: &mut otter_gc::GcHeap) -> JsObject {
    object::get(global, heap, "Intl")
        .and_then(|v| v.as_object())
        .expect("Intl namespace must be installed before Intl.<Kind> constructors")
}

/// Install the `Intl` namespace and the eight `Intl.<Kind>`
/// constructors with their prototype methods.
pub fn install(heap: &mut otter_gc::GcHeap, global: JsObject) -> Result<(), JsSurfaceError> {
    use crate::intrinsic_install::BuiltinIntrinsic;

    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let global = scope.local(global, heap);
    let intl = scope.local(
        NamespaceBuilder::from_spec(heap, &INTL_SPEC)?.build()?,
        heap,
    );
    // §8.1 — the namespace inherits the canonical realm Object prototype.
    let object_prototype = match object::get(global.for_store(heap), heap, "Object")
        .and_then(|constructor| constructor.as_native_function())
    {
        Some(constructor) => constructor
            .own_property_descriptor(heap, "prototype")
            .and_then(|descriptor| match descriptor.kind {
                object::DescriptorKind::Data { value } => value.as_object(),
                object::DescriptorKind::Accessor { .. } => None,
            }),
        None => None,
    };
    let mut intl = intl.for_store(heap);
    if let Some(prototype) = object_prototype
        && !object::set_prototype(&mut intl, heap, Some(prototype))?
    {
        return Err(JsSurfaceError::DefinePropertyFailed("Intl.[[Prototype]]"));
    }
    crate::bootstrap::define_global_value(
        global.for_store(heap),
        heap,
        "Intl",
        Value::object(intl),
    )?;

    CollatorIntrinsic::install(heap, global.for_store(heap))?;
    NumberFormatIntrinsic::install(heap, global.for_store(heap))?;
    DateTimeFormatIntrinsic::install(heap, global.for_store(heap))?;
    PluralRulesIntrinsic::install(heap, global.for_store(heap))?;
    RelativeTimeFormatIntrinsic::install(heap, global.for_store(heap))?;
    ListFormatIntrinsic::install(heap, global.for_store(heap))?;
    DisplayNamesIntrinsic::install(heap, global.for_store(heap))?;
    SegmenterIntrinsic::install(heap, global.for_store(heap))?;
    LocaleIntrinsic::install(heap, global.for_store(heap))?;
    DurationFormatIntrinsic::install(heap, global.for_store(heap))?;
    Ok(())
}

/// Install the `@@toStringTag` on every `Intl.<Class>.prototype` at
/// construction time (each `couch!` carries a `string_tag`). Fanned out
/// by [`crate::intrinsics::placeholders::IntlIntrinsic::install_well_knowns`]
/// because the per-class intrinsics are not standalone bootstrap
/// entries.
pub fn install_well_knowns(
    heap: &mut otter_gc::GcHeap,
    global: JsObject,
    well_known: &crate::symbol::WellKnownSymbols,
) -> Result<(), JsSurfaceError> {
    use crate::intrinsic_install::BuiltinIntrinsic;

    CollatorIntrinsic::install_well_knowns(heap, global, well_known)?;
    NumberFormatIntrinsic::install_well_knowns(heap, global, well_known)?;
    DateTimeFormatIntrinsic::install_well_knowns(heap, global, well_known)?;
    PluralRulesIntrinsic::install_well_knowns(heap, global, well_known)?;
    RelativeTimeFormatIntrinsic::install_well_knowns(heap, global, well_known)?;
    ListFormatIntrinsic::install_well_knowns(heap, global, well_known)?;
    DisplayNamesIntrinsic::install_well_knowns(heap, global, well_known)?;
    SegmenterIntrinsic::install_well_knowns(heap, global, well_known)?;
    LocaleIntrinsic::install_well_knowns(heap, global, well_known)?;
    DurationFormatIntrinsic::install_well_knowns(heap, global, well_known)?;
    crate::intl::namespace::install_namespace_well_knowns(heap, global, well_known)?;
    Ok(())
}

const INTL_SPEC: NamespaceSpec = NamespaceSpec {
    name: "Intl",
    methods: crate::intl::namespace::INTL_NAMESPACE_METHODS,
    accessors: &[],
    constants: &[],
    attrs: Attr::global_binding(),
};

/// `Intl.<Kind>(...)` / `new Intl.<Kind>(...)` shared constructor body:
/// resolves the option bag through each class's `resolve_ctx` (firing
/// JS option getters in spec order) and allocates the `JsIntl` payload.
fn intl_construct(
    kind: IntlKind,
    requires_new: bool,
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let class = kind.class_name();
    if requires_new && !ctx.is_construct_call() {
        return Err(NativeError::TypeError {
            name: class,
            reason: "constructor requires 'new'".to_string(),
        });
    }
    let prototype_override = if ctx.is_construct_call() {
        crate::bootstrap::native_new_target_prototype(ctx, class)?
    } else {
        None
    };
    let locale = args.argument(0);
    let options = args.argument(1);

    // Every formatter resolves its option bag through the spec-faithful
    // `NativeCtx` ladder (firing getters in observation order). `Locale`
    // and `DurationFormat` have dedicated constructors elsewhere.
    let ctx_payload = match kind {
        IntlKind::NumberFormat => Some(
            crate::intl::number_format::resolve_ctx(ctx, locale, options)
                .map(crate::intl::payload::IntlPayload::NumberFormat),
        ),
        IntlKind::Collator => Some(
            crate::intl::collator::resolve_ctx(ctx, locale, options)
                .map(crate::intl::payload::IntlPayload::Collator),
        ),
        IntlKind::DisplayNames => Some(
            crate::intl::display_names::resolve_ctx(ctx, locale, options)
                .map(crate::intl::payload::IntlPayload::DisplayNames),
        ),
        IntlKind::ListFormat => Some(
            crate::intl::list_format::resolve_ctx(ctx, locale, options)
                .map(crate::intl::payload::IntlPayload::ListFormat),
        ),
        IntlKind::RelativeTimeFormat => Some(
            crate::intl::relative_time_format::resolve_ctx(ctx, locale, options)
                .map(crate::intl::payload::IntlPayload::RelativeTimeFormat),
        ),
        IntlKind::Segmenter => Some(
            crate::intl::segmenter::resolve_ctx(ctx, locale, options)
                .map(crate::intl::payload::IntlPayload::Segmenter),
        ),
        IntlKind::PluralRules => Some(
            crate::intl::plural_rules::resolve_ctx(ctx, locale, options)
                .map(crate::intl::payload::IntlPayload::PluralRules),
        ),
        IntlKind::DateTimeFormat => Some(
            crate::intl::date_time_format::resolve_ctx(ctx, locale, options)
                .map(crate::intl::payload::IntlPayload::DateTimeFormat),
        ),
        // `Intl.Locale` / `Intl.DurationFormat` have their own dedicated
        // constructors and never reach this shared helper.
        IntlKind::Locale | IntlKind::DurationFormat => None,
    };
    let payload = ctx_payload.ok_or_else(|| NativeError::TypeError {
        name: class,
        reason: "constructor is not dispatched through the shared Intl path".to_string(),
    })??;
    let intl = crate::intl::payload::JsIntl::new(ctx.heap_mut(), payload).map_err(|_| {
        NativeError::TypeError {
            name: class,
            reason: "out of memory".to_string(),
        }
    })?;
    let value = Value::intl(intl);
    if let Some(proto) = prototype_override {
        ctx.interp_mut()
            .set_non_gc_exotic_prototype_override(&value, Some(proto));
    }
    // §Legacy Intl-constructed objects — a call form (`Intl.<Kind>.call(x)`)
    // whose receiver inherits from %<Kind>.prototype% chains the fresh
    // formatter onto the receiver under %FallbackSymbol% and returns the
    // receiver; prototype methods unwrap through the same symbol.
    if !ctx.is_construct_call() && matches!(kind, IntlKind::DateTimeFormat | IntlKind::NumberFormat)
    {
        let this = ctx.this_value().get();
        // An Intl service instance receiver (its own props live in the
        // identity-keyed exotic bag) chains exactly like an ordinary
        // object inheriting from the class prototype.
        let target_bag = if let Some(receiver) = this.as_object() {
            receiver_inherits_class_prototype(ctx, class, receiver).then_some(receiver)
        } else if this.as_intl(ctx.heap()).is_some()
            && intl_value_inherits_class_prototype(ctx, class, this)
        {
            ctx.interp_mut()
                .ensure_non_gc_exotic_user_props(&this)
                .map_err(|_| NativeError::TypeError {
                    name: class,
                    reason: "out of memory".to_string(),
                })?
        } else {
            None
        };
        if let Some(receiver) = target_bag {
            let symbol =
                ctx.interp_mut()
                    .intl_fallback_symbol()
                    .map_err(|_| NativeError::TypeError {
                        name: class,
                        reason: "out of memory".to_string(),
                    })?;
            let descriptor = crate::object::PropertyDescriptor::data(value, false, false, false);
            crate::object::define_own_symbol_property(
                receiver,
                ctx.heap_mut(),
                symbol,
                descriptor,
            )?;
            return Ok(this);
        }
    }
    Ok(value)
}

/// As [`receiver_inherits_class_prototype`] for a non-`JsObject`
/// receiver (an Intl service instance): walk [[GetPrototypeOf]] from
/// the value through the interpreter's exotic-aware resolver.
fn intl_value_inherits_class_prototype(
    ctx: &mut NativeCtx<'_>,
    class: &'static str,
    receiver: Value,
) -> bool {
    let global = ctx.interp_mut().global_this();
    let ctor = crate::object::get(global, ctx.heap(), "Intl")
        .and_then(|intl| intl.as_object())
        .and_then(|intl| crate::object::get(intl, ctx.heap(), class))
        .and_then(|ctor| ctor.as_native_function());
    let Some(ctor) = ctor else {
        return false;
    };
    let Some(descriptor) = ctor.own_property_descriptor(ctx.heap(), "prototype") else {
        return false;
    };
    let class_prototype = match &descriptor.kind {
        crate::object::DescriptorKind::Data { value } => value.as_object(),
        crate::object::DescriptorKind::Accessor { .. } => None,
    };
    let Some(class_prototype) = class_prototype else {
        return false;
    };
    let mut current = receiver;
    for _ in 0..128 {
        let Ok(proto) = ctx.interp_mut().get_prototype_for_op(&current) else {
            return false;
        };
        if proto.is_null() || proto.is_undefined() {
            return false;
        }
        if proto.as_object() == Some(class_prototype) {
            return true;
        }
        current = proto;
    }
    false
}

/// Does `receiver`'s prototype chain contain `%Intl.<class>.prototype%`?
/// (OrdinaryHasInstance against the current realm's constructor.)
fn receiver_inherits_class_prototype(
    ctx: &mut NativeCtx<'_>,
    class: &'static str,
    receiver: crate::object::JsObject,
) -> bool {
    let global = ctx.interp_mut().global_this();
    let ctor = crate::object::get(global, ctx.heap(), "Intl")
        .and_then(|intl| intl.as_object())
        .and_then(|intl| crate::object::get(intl, ctx.heap(), class))
        .and_then(|ctor| ctor.as_native_function());
    let Some(ctor) = ctor else {
        return false;
    };
    let Some(descriptor) = ctor.own_property_descriptor(ctx.heap(), "prototype") else {
        return false;
    };
    let class_prototype = match &descriptor.kind {
        crate::object::DescriptorKind::Data { value } => value.as_object(),
        crate::object::DescriptorKind::Accessor { .. } => None,
    };
    let Some(class_prototype) = class_prototype else {
        return false;
    };
    let mut current = crate::object::prototype(receiver, ctx.heap());
    let mut hops = 0;
    while let Some(proto) = current {
        if proto == class_prototype {
            return true;
        }
        hops += 1;
        if hops > 128 {
            return false;
        }
        current = crate::object::prototype(proto, ctx.heap());
    }
    false
}

fn collator_ctor(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    intl_construct(IntlKind::Collator, false, ctx, args)
}
fn number_format_ctor(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    intl_construct(IntlKind::NumberFormat, false, ctx, args)
}
fn date_time_format_ctor(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    intl_construct(IntlKind::DateTimeFormat, false, ctx, args)
}
fn plural_rules_ctor(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    intl_construct(IntlKind::PluralRules, true, ctx, args)
}
fn relative_time_format_ctor(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    intl_construct(IntlKind::RelativeTimeFormat, true, ctx, args)
}
fn list_format_ctor(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    intl_construct(IntlKind::ListFormat, true, ctx, args)
}
fn display_names_ctor(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    intl_construct(IntlKind::DisplayNames, true, ctx, args)
}
fn segmenter_ctor(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    intl_construct(IntlKind::Segmenter, true, ctx, args)
}

// §10 Collator.
otter_macros::couch! {
    name = "Collator",
    feature = CORE,
    intrinsic = CollatorIntrinsic,
    constructor = (length = 0, call = collator_ctor),
    statics = {
        "supportedLocalesOf" / 1 => crate::intl::supported::supported_locales_of,
    },
    prototype = {
        methods = {
            "resolvedOptions" / 0 => crate::intl::collator::collator_resolved_options,
        },
        accessors = [
            ("compare", get = crate::intl::collator::collator_compare_getter),
        ],
    },
    install_on = crate::intl::bootstrap::intl_host,
    string_tag = "Intl.Collator",
}

// §11 NumberFormat.
otter_macros::couch! {
    name = "NumberFormat",
    feature = CORE,
    intrinsic = NumberFormatIntrinsic,
    constructor = (length = 0, call = number_format_ctor),
    statics = {
        "supportedLocalesOf" / 1 => crate::intl::supported::supported_locales_of,
    },
    prototype = {
        methods = {
            "formatToParts"        / 1 => crate::intl::number_format::number_format_format_to_parts,
            "formatRange"          / 2 => crate::intl::number_format::number_format_format_range,
            "formatRangeToParts"   / 2 => crate::intl::number_format::number_format_format_range_to_parts,
            "resolvedOptions"      / 0 => crate::intl::number_format::number_format_resolved_options,
        },
        accessors = [
            ("format", get = crate::intl::number_format::number_format_format_getter),
        ],
    },
    install_on = crate::intl::bootstrap::intl_host,
    string_tag = "Intl.NumberFormat",
}

// §12 DateTimeFormat.
otter_macros::couch! {
    name = "DateTimeFormat",
    feature = CORE,
    intrinsic = DateTimeFormatIntrinsic,
    constructor = (length = 0, call = date_time_format_ctor),
    statics = {
        "supportedLocalesOf" / 1 => crate::intl::supported::supported_locales_of,
    },
    prototype = {
        methods = {
            "formatToParts"        / 1 => crate::intl::date_time_format::date_time_format_format_to_parts,
            "formatRange"          / 2 => crate::intl::date_time_format::date_time_format_format_range,
            "formatRangeToParts"   / 2 => crate::intl::date_time_format::date_time_format_format_range_to_parts,
            "resolvedOptions"      / 0 => crate::intl::date_time_format::date_time_format_resolved_options,
        },
        accessors = [
            ("format", get = crate::intl::date_time_format::date_time_format_format_getter),
        ],
    },
    install_on = crate::intl::bootstrap::intl_host,
    string_tag = "Intl.DateTimeFormat",
}

// §16 PluralRules.
otter_macros::couch! {
    name = "PluralRules",
    feature = CORE,
    intrinsic = PluralRulesIntrinsic,
    constructor = (length = 0, call = plural_rules_ctor),
    statics = {
        "supportedLocalesOf" / 1 => crate::intl::supported::supported_locales_of,
    },
    prototype = {
        methods = {
            "select"          / 1 => crate::intl::plural_rules::plural_rules_select,
            "selectRange"     / 2 => crate::intl::plural_rules::plural_rules_select_range,
            "resolvedOptions" / 0 => crate::intl::plural_rules::plural_rules_resolved_options,
        },
    },
    install_on = crate::intl::bootstrap::intl_host,
    string_tag = "Intl.PluralRules",
}

// §18 RelativeTimeFormat.
otter_macros::couch! {
    name = "RelativeTimeFormat",
    feature = CORE,
    intrinsic = RelativeTimeFormatIntrinsic,
    constructor = (length = 0, call = relative_time_format_ctor),
    statics = {
        "supportedLocalesOf" / 1 => crate::intl::supported::supported_locales_of,
    },
    prototype = {
        methods = {
            "format"          / 2 => crate::intl::relative_time_format::relative_time_format_format,
            "formatToParts"   / 2 => crate::intl::relative_time_format::relative_time_format_format_to_parts,
            "resolvedOptions" / 0 => crate::intl::relative_time_format::relative_time_format_resolved_options,
        },
    },
    install_on = crate::intl::bootstrap::intl_host,
    string_tag = "Intl.RelativeTimeFormat",
}

// §13 ListFormat.
otter_macros::couch! {
    name = "ListFormat",
    feature = CORE,
    intrinsic = ListFormatIntrinsic,
    constructor = (length = 0, call = list_format_ctor),
    statics = {
        "supportedLocalesOf" / 1 => crate::intl::supported::supported_locales_of,
    },
    prototype = {
        methods = {
            "format"          / 1 => crate::intl::list_format::list_format_format,
            "formatToParts"   / 1 => crate::intl::list_format::list_format_format_to_parts,
            "resolvedOptions" / 0 => crate::intl::list_format::list_format_resolved_options,
        },
    },
    install_on = crate::intl::bootstrap::intl_host,
    string_tag = "Intl.ListFormat",
}

// §14 DisplayNames.
otter_macros::couch! {
    name = "DisplayNames",
    feature = CORE,
    intrinsic = DisplayNamesIntrinsic,
    constructor = (length = 2, call = display_names_ctor),
    statics = {
        "supportedLocalesOf" / 1 => crate::intl::supported::supported_locales_of,
    },
    prototype = {
        methods = {
            "of"              / 1 => crate::intl::display_names::display_names_of,
            "resolvedOptions" / 0 => crate::intl::display_names::display_names_resolved_options,
        },
    },
    install_on = crate::intl::bootstrap::intl_host,
    string_tag = "Intl.DisplayNames",
}

// §19 Segmenter.
otter_macros::couch! {
    name = "Segmenter",
    feature = CORE,
    intrinsic = SegmenterIntrinsic,
    constructor = (length = 0, call = segmenter_ctor),
    statics = {
        "supportedLocalesOf" / 1 => crate::intl::supported::supported_locales_of,
    },
    prototype = {
        methods = {
            "segment"         / 1 => crate::intl::segmenter::segmenter_segment,
            "resolvedOptions" / 0 => crate::intl::segmenter::segmenter_resolved_options,
        },
    },
    install_on = crate::intl::bootstrap::intl_host,
    string_tag = "Intl.Segmenter",
}

// §1 DurationFormat (Intl DurationFormat proposal).
otter_macros::couch! {
    name = "DurationFormat",
    feature = CORE,
    intrinsic = DurationFormatIntrinsic,
    constructor = (length = 0, call = crate::intl::duration_format::duration_format_ctor),
    statics = {
        "supportedLocalesOf" / 1 => crate::intl::supported::supported_locales_of,
    },
    prototype = {
        methods = {
            "format"          / 1 => crate::intl::duration_format::format,
            "formatToParts"   / 1 => crate::intl::duration_format::format_to_parts,
            "resolvedOptions" / 0 => crate::intl::duration_format::resolved_options,
        },
    },
    install_on = crate::intl::bootstrap::intl_host,
    string_tag = "Intl.DurationFormat",
}

// §14 Locale.
otter_macros::couch! {
    name = "Locale",
    feature = CORE,
    intrinsic = LocaleIntrinsic,
    constructor = (length = 1, call = crate::intl::locale::locale_ctor),
    prototype = {
        methods = {
            "maximize" / 0 => crate::intl::locale::maximize,
            "minimize" / 0 => crate::intl::locale::minimize,
            "toString" / 0 => crate::intl::locale::to_string,
            "getCalendars" / 0 => crate::intl::locale::get_calendars,
            "getCollations" / 0 => crate::intl::locale::get_collations,
            "getHourCycles" / 0 => crate::intl::locale::get_hour_cycles,
            "getNumberingSystems" / 0 => crate::intl::locale::get_numbering_systems,
            "getTimeZones" / 0 => crate::intl::locale::get_time_zones,
            "getTextInfo" / 0 => crate::intl::locale::get_text_info,
            "getWeekInfo" / 0 => crate::intl::locale::get_week_info,
        },
        accessors = [
            ("baseName",        get = crate::intl::locale::get_base_name),
            ("language",        get = crate::intl::locale::get_language),
            ("script",          get = crate::intl::locale::get_script),
            ("region",          get = crate::intl::locale::get_region),
            ("variants",        get = crate::intl::locale::get_variants),
            ("calendar",        get = crate::intl::locale::get_calendar),
            ("firstDayOfWeek",  get = crate::intl::locale::get_first_day_of_week),
            ("collation",       get = crate::intl::locale::get_collation),
            ("hourCycle",       get = crate::intl::locale::get_hour_cycle),
            ("caseFirst",       get = crate::intl::locale::get_case_first),
            ("numeric",         get = crate::intl::locale::get_numeric),
            ("numberingSystem", get = crate::intl::locale::get_numbering_system),
        ],
    },
    install_on = crate::intl::bootstrap::intl_host,
    string_tag = "Intl.Locale",
}
