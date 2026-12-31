//! `#[derive(Pelt)]` proc macro — `SafeTraceable` for GC bodies.
//!
//! Derive implements `::otter_gc::SafeTraceable`, optionally with an image writer.
//! Every field that is not annotated with `#[pelt(skip)]` is funneled
//! through [`::otter_vm::__macro_support::pelt::PeltField::pelt_trace`]; missing
//! `PeltField` impls surface as ordinary compile errors at the field
//! span. Typed images include every active field, including skipped scalars.
//!
//! # Contents
//!
//! - [`expand`] — entry called from the proc-macro shim in
//!   [`crate::pelt_derive`](super).
//! - [`Args`] — parsed top-level `#[pelt(...)]` attributes (`tag` is
//!   required).
//!
//! # Invariants
//!
//! - The derive supports `struct` items (named or tuple) and `enum`
//!   items (mixed unit / tuple / named variants). Unions are
//!   rejected.
//! - The `#[pelt(tag = CONST)]` attribute is required. Reusing the
//!   already-existing per-body `_TYPE_TAG` const keeps tag
//!   coordination centralised in the body's own module.
//! - `#[pelt(value_cell)]` declares a value cell: the body must keep a
//!   `map` field at offset 0 (checked at compile time) holding
//!   `CellMap::of_type(tag)`, and the impl declares that map word.
//! - `#[pelt(image_scalars)]` writes each initialized field of a fixed-size
//!   struct or a named `#[repr(u8)]` enum at its native offset. Enum
//!   discriminants must be implicit. Each field implements `ImageScalar`.
//! - `#[pelt(image_trace_once)]` opts into a single image relocation pass.
//!   All traced fields must only rewrite their own slots, without rebuilding
//!   cached state from the contents of other bodies.
//! - An ephemeron walk also declares the weak processing used for allocation and restore.
//! - The expansion never references items outside `::otter_gc::*` and
//!   `::otter_vm::__macro_support::pelt::*`, so downstream crates do not need to import
//!   anything beyond the derive itself.
//!
//! # See also
//!
//! - [`otter_vm::pelt`] — `PeltField` trait + blanket impls.
//! - [`docs/book/src/macros/design.md`](../../../docs/book/src/macros/design.md).

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::quote;
use syn::parse::ParseStream;
use syn::{
    Attribute, Data, DataStruct, DeriveInput, Expr, Fields, Ident, Index, Path, Result, Token,
    parse_macro_input,
};

pub(crate) fn expand(input: TokenStream) -> TokenStream {
    let derive_input = parse_macro_input!(input as DeriveInput);

    let args = match parse_top_attrs(&derive_input.attrs) {
        Ok(a) => a,
        Err(err) => return err.to_compile_error().into(),
    };

    let tag = match args.tag {
        Some(t) => t,
        None => {
            return syn::Error::new(
                Span::call_site(),
                "missing required `#[pelt(tag = <CONST>)]` attribute on the body",
            )
            .to_compile_error()
            .into();
        }
    };

    let image_trace_once = args.image_trace_once;
    let body_ident = derive_input.ident;
    let (image_record, image_fields) = if args.image_scalars {
        let record = match &derive_input.data {
            Data::Struct(body) if !body.fields.is_empty() => {
                let members = body.fields.members();
                quote! { ::otter_gc::image_record!(#body_ident, #(#members),*); }
            }
            Data::Enum(body) => match enum_image(&body_ident, &derive_input.attrs, body) {
                Ok(writer) => writer,
                Err(err) => return err.to_compile_error().into(),
            },
            _ => {
                return syn::Error::new(
                    body_ident.span(),
                    "`image_scalars` requires a nonempty struct or a #[repr(u8)] enum",
                )
                .to_compile_error()
                .into();
            }
        };
        (record, quote! { ::otter_gc::image_scalars!(record); })
    } else {
        (quote! {}, quote! {})
    };
    let trace_body = match derive_input.data {
        Data::Struct(DataStruct { fields, .. }) => {
            let trace_calls = match field_calls(&fields) {
                Ok(calls) => calls,
                Err(err) => return err.to_compile_error().into(),
            };
            if trace_calls.is_empty() {
                quote! { let _ = visitor; }
            } else {
                quote! { #(#trace_calls)* }
            }
        }
        Data::Enum(data_enum) => match enum_trace_body(&data_enum) {
            Ok(body) => body,
            Err(err) => return err.to_compile_error().into(),
        },
        Data::Union(_) => {
            return syn::Error::new(Span::call_site(), "#[derive(Pelt)] does not support unions")
                .to_compile_error()
                .into();
        }
    };

    let kind = args
        .weak_kind
        .unwrap_or_else(|| Ident::new("Ephemeron", Span::call_site()));
    let ephemeron_fn = args.ephemeron_via.as_ref().map(|path| {
        quote! {
            const WEAK_KIND: Option<::otter_gc::WeakKind> = Some(::otter_gc::WeakKind::#kind);
            fn trace_ephemeron_slots_safe(
                &mut self,
                visitor: &mut ::otter_gc::trace::EphemeronVisitor<'_>,
            ) {
                #path(self, visitor);
            }
        }
    });

    let map_word = args.value_cell.then(|| {
        quote! {
            const MAP: ::otter_gc::cell_map::MapLayout<Self> =
                ::otter_gc::cell_map::MapLayout::new(
                    ::otter_gc::cell_map::MapWord::of_type(#tag),
                    ::core::mem::offset_of!(Self,map),
                    |body:&Self|body.map.word(),
                );
        }
    });

    quote! {
        #image_record
        impl ::otter_gc::SafeTraceable for #body_ident {
            const TYPE_TAG: u8 = #tag;
            const IMAGE_TRACE_ONCE: bool = #image_trace_once;
            #map_word
            #image_fields

            fn trace_slots_safe(
                &mut self,
                visitor: &mut ::otter_gc::BodyTracer<'_>,
            ) {
                #trace_body
            }

            #ephemeron_fn
        }
    }
    .into()
}

fn parse_top_attrs(attrs: &[Attribute]) -> Result<Args> {
    let mut tag: Option<Expr> = None;
    let mut weak_kind: Option<Ident> = None;
    let mut ephemeron_via: Option<Path> = None;
    let mut image_scalars = false;
    let mut image_trace_once = false;
    let mut value_cell = false;
    for attr in attrs {
        if !attr.path().is_ident("pelt") {
            continue;
        }
        attr.parse_args_with(|input: ParseStream<'_>| -> Result<()> {
            while !input.is_empty() {
                let key: Ident = input.parse()?;
                if key == "tag" {
                    input.parse::<Token![=]>()?;
                    if tag.is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate `tag`"));
                    }
                    tag = Some(input.parse()?);
                } else if key == "image_scalars" {
                    if image_scalars {
                        return Err(syn::Error::new(key.span(), "duplicate `image_scalars`"));
                    }
                    image_scalars = true;
                } else if key == "image_trace_once" {
                    if image_trace_once {
                        return Err(syn::Error::new(key.span(), "duplicate `image_trace_once`"));
                    }
                    image_trace_once = true;
                } else if key == "value_cell" {
                    value_cell = true;
                } else if key == "weak_kind" {
                    input.parse::<Token![=]>()?;
                    if weak_kind.is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate weak_kind"));
                    }
                    weak_kind = Some(input.parse()?);
                } else if key == "ephemeron_via" {
                    input.parse::<Token![=]>()?;
                    if ephemeron_via.is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate `ephemeron_via`"));
                    }
                    ephemeron_via = Some(input.parse()?);
                } else {
                    return Err(syn::Error::new(
                        key.span(),
                        format!("unknown top-level pelt attribute `{key}`"),
                    ));
                }
                if input.peek(Token![,]) {
                    input.parse::<Token![,]>()?;
                }
            }
            Ok(())
        })?;
    }
    if let Some(kind) = &weak_kind
        && ephemeron_via.is_none()
    {
        return Err(syn::Error::new(
            kind.span(),
            "weak_kind requires ephemeron_via",
        ));
    }
    Ok(Args {
        tag,
        weak_kind,
        ephemeron_via,
        image_trace_once,
        image_scalars,
        value_cell,
    })
}

struct Args {
    tag: Option<Expr>,
    weak_kind: Option<Ident>,
    ephemeron_via: Option<Path>,
    /// The body is a value cell whose `map` field, at offset 0, holds its
    /// type map word.
    value_cell: bool,
    image_trace_once: bool,
    image_scalars: bool,
}

/// A primitive-repr data enum is a union of C records. Each record begins
/// with the discriminant, followed by that variant's fields in source order.
/// Generate only offsets. The temporary record is never constructed or read.
fn enum_image(
    ident: &Ident,
    attrs: &[Attribute],
    data: &syn::DataEnum,
) -> Result<proc_macro2::TokenStream> {
    let mut repr = attrs.iter().filter(|attr| attr.path().is_ident("repr"));
    if !repr
        .next()
        .is_some_and(|attr| attr.parse_args::<Ident>().is_ok_and(|name| name == "u8"))
        || repr.next().is_some()
    {
        return Err(syn::Error::new(
            ident.span(),
            "typed enum images require exactly #[repr(u8)]",
        ));
    }
    let mut arms = Vec::with_capacity(data.variants.len());
    for (ordinal, variant) in data.variants.iter().enumerate() {
        let name = &variant.ident;
        let Fields::Named(fields) = &variant.fields else {
            return Err(syn::Error::new(
                name.span(),
                "typed enum images require named fields",
            ));
        };
        if variant.discriminant.is_some() {
            return Err(syn::Error::new(
                name.span(),
                "typed enum images require implicit discriminants",
            ));
        }
        let tag = u8::try_from(ordinal)
            .map_err(|_| syn::Error::new(name.span(), "too many variants for u8"))?;
        let names = fields.named.iter().map(|field| &field.ident);
        let types = fields.named.iter().map(|field| &field.ty);
        let bindings: Vec<_> = (0..fields.named.len())
            .map(|i| quote::format_ident!("__field_{i}"))
            .collect();
        let slots = (1..=fields.named.len()).map(Index::from);
        arms.push(quote! {
            Self::#name { #(#names: #bindings),* } => {
                #[repr(C)]
                struct VariantRecord(u8, #(#types),*);
                dst[0] = #tag;
                #(
                    ::otter_gc::trace::ImageScalar::write_image_at(
                        #bindings, dst, ::core::mem::offset_of!(VariantRecord, #slots)
                    );
                )*
            }
        });
    }
    Ok(quote! {
        impl ::otter_gc::trace::ImageScalar for #ident {
            fn write_image_scalar(&self, dst: &mut [u8]) {
                assert_eq!(dst.len(), ::core::mem::size_of::<Self>());
                match self { #(#arms),* }
            }
        }
    })
}

/// Build the body of `trace_slots_safe` for an `enum` body. The
/// expansion is a single `match self { … }` whose arms bind each
/// non-skip field by value-borrow and dispatch through
/// `PeltField::pelt_trace` (or the per-field `via` path).
fn enum_trace_body(data: &syn::DataEnum) -> Result<proc_macro2::TokenStream> {
    if data.variants.is_empty() {
        return Ok(quote! { let _ = visitor; });
    }
    let mut arms: Vec<proc_macro2::TokenStream> = Vec::with_capacity(data.variants.len());
    let mut any_traced_field = false;
    for variant in &data.variants {
        let var_ident = &variant.ident;
        match &variant.fields {
            Fields::Named(named) => {
                let mut binders: Vec<proc_macro2::TokenStream> = Vec::new();
                let mut calls: Vec<proc_macro2::TokenStream> = Vec::new();
                let mut any_traced = false;
                for f in &named.named {
                    let attrs = parse_field_attrs(&f.attrs)?;
                    let name = f.ident.as_ref().expect("named field has ident");
                    if attrs.skip {
                        binders.push(quote! { #name: _ });
                    } else {
                        binders.push(quote! { #name });
                        let access = quote! { #name };
                        calls.push(emit_field_call(&access, attrs.via.as_ref()));
                        any_traced = true;
                    }
                }
                if any_traced {
                    any_traced_field = true;
                    arms.push(quote! {
                        Self::#var_ident { #( #binders ),* } => { #( #calls )* }
                    });
                } else {
                    arms.push(quote! {
                        Self::#var_ident { .. } => {}
                    });
                }
            }
            Fields::Unnamed(unnamed) => {
                let mut binders: Vec<proc_macro2::TokenStream> = Vec::new();
                let mut calls: Vec<proc_macro2::TokenStream> = Vec::new();
                let mut any_traced = false;
                for (i, f) in unnamed.unnamed.iter().enumerate() {
                    let attrs = parse_field_attrs(&f.attrs)?;
                    let bind_ident = Ident::new(&format!("__pelt_{i}"), Span::call_site());
                    if attrs.skip {
                        binders.push(quote! { _ });
                    } else {
                        let access = quote! { #bind_ident };
                        calls.push(emit_field_call(&access, attrs.via.as_ref()));
                        binders.push(quote! { #bind_ident });
                        any_traced = true;
                    }
                }
                if any_traced {
                    any_traced_field = true;
                    arms.push(quote! {
                        Self::#var_ident(#( #binders ),*) => { #( #calls )* }
                    });
                } else {
                    arms.push(quote! {
                        Self::#var_ident(..) => {}
                    });
                }
            }
            Fields::Unit => {
                arms.push(quote! {
                    Self::#var_ident => {}
                });
            }
        }
    }
    let prefix = if any_traced_field {
        quote! {}
    } else {
        quote! { let _ = visitor; }
    };
    Ok(quote! {
        #prefix
        match self {
            #( #arms ),*
        }
    })
}

fn field_calls(fields: &Fields) -> Result<Vec<proc_macro2::TokenStream>> {
    let mut calls = Vec::new();
    match fields {
        Fields::Named(named) => {
            for f in &named.named {
                let attrs = parse_field_attrs(&f.attrs)?;
                if attrs.skip {
                    continue;
                }
                let name = f.ident.as_ref().expect("named field has ident");
                let access = quote! { &mut self.#name };
                calls.push(emit_field_call(&access, attrs.via.as_ref()));
            }
        }
        Fields::Unnamed(unnamed) => {
            for (i, f) in unnamed.unnamed.iter().enumerate() {
                let attrs = parse_field_attrs(&f.attrs)?;
                if attrs.skip {
                    continue;
                }
                let idx = Index::from(i);
                let access = quote! { &mut self.#idx };
                calls.push(emit_field_call(&access, attrs.via.as_ref()));
            }
        }
        Fields::Unit => {}
    }
    Ok(calls)
}

fn emit_field_call(
    access: &proc_macro2::TokenStream,
    via: Option<&Path>,
) -> proc_macro2::TokenStream {
    match via {
        Some(path) => quote! { #path(#access, visitor); },
        None => quote! {
            <_ as ::otter_vm::__macro_support::pelt::PeltField>::pelt_trace(#access, visitor);
        },
    }
}

#[derive(Default)]
struct FieldAttrs {
    skip: bool,
    via: Option<Path>,
}

fn parse_field_attrs(attrs: &[Attribute]) -> Result<FieldAttrs> {
    let mut out = FieldAttrs::default();
    for attr in attrs {
        if !attr.path().is_ident("pelt") {
            continue;
        }
        attr.parse_args_with(|input: ParseStream<'_>| -> Result<()> {
            while !input.is_empty() {
                let key: Ident = input.parse()?;
                if key == "skip" {
                    out.skip = true;
                } else if key == "via" {
                    input.parse::<Token![=]>()?;
                    if out.via.is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate `via`"));
                    }
                    out.via = Some(input.parse()?);
                } else {
                    return Err(syn::Error::new(
                        key.span(),
                        format!("unknown per-field pelt attribute `{key}`"),
                    ));
                }
                if input.peek(Token![,]) {
                    input.parse::<Token![,]>()?;
                }
            }
            Ok(())
        })?;
    }
    if out.skip && out.via.is_some() {
        return Err(syn::Error::new(
            Span::call_site(),
            "`#[pelt(skip)]` and `#[pelt(via = ...)]` are mutually exclusive on the same field",
        ));
    }
    Ok(out)
}
