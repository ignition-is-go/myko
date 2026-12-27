//! The stored form of a type, from its definition, and a crate's file of them.

use std::collections::BTreeSet;

use proc_macro2::{Span, TokenStream, TokenTree};
use quote::quote;
use serde_derive_internals::{Ctxt, Derive, ast, attr};
use syn::{
    DeriveInput, Expr, ExprPath, Ident, LitInt, LitStr, Result, Token, parenthesized,
    parse::{Parse, ParseStream},
    punctuated::Punctuated,
};

/// `1 = reader`.
pub struct Reads {
    from: LitInt,
    read: ExprPath,
}

impl Parse for Reads {
    fn parse(input: ParseStream) -> Result<Self> {
        let from: LitInt = input.parse()?;
        from.base10_parse::<u32>()?;
        input.parse::<Token![=]>()?;
        Ok(Self {
            from,
            read: input.parse()?,
        })
    }
}

/// `(1 = reader, 3 = reader)`.
pub fn parse_reads(input: ParseStream) -> Result<Vec<Reads>> {
    let content;
    parenthesized!(content in input);
    Ok(Punctuated::<Reads, Token![,]>::parse_terminated(&content)?
        .into_iter()
        .collect())
}

fn reads_tokens(reads: &[Reads], krate: &syn::Path) -> TokenStream {
    let reads = reads
        .iter()
        .map(|Reads { from, read }| quote!(#krate::stored::Reads { from: #from, read: #read }));
    quote!(&[#(#reads),*])
}

/// `1 = reader` or `1..=3 = reader`, by majors of another crate.
struct ReadsThere {
    from: u32,
    to: u32,
    read: ExprPath,
}

impl Parse for ReadsThere {
    fn parse(input: ParseStream) -> Result<Self> {
        let from: LitInt = input.parse()?;
        let from: u32 = from.base10_parse()?;
        let to = if input.parse::<Option<Token![..=]>>()?.is_some() {
            input.parse::<LitInt>()?.base10_parse()?
        } else {
            from
        };
        input.parse::<Token![=]>()?;
        Ok(Self {
            from,
            to,
            read: input.parse()?,
        })
    }
}

/// Whether `reads` names each major from its first up to the last before
/// `until` once, and in order.
fn names_each(reads: &[ReadsThere], until: u32) -> std::result::Result<(), String> {
    let mut next = reads.first().map(|one| one.from);
    for one in reads {
        if next != Some(one.from) || one.to < one.from {
            return Err(format!(
                "the readers do not follow each other: one ends before major {}, and the next \
                 reads {} to {}",
                next.unwrap_or_default(),
                one.from,
                one.to
            ));
        }
        next = one.to.checked_add(1);
    }
    match next {
        Some(next) if next == until => Ok(()),
        next => Err(format!(
            "the readers name the majors before {}, and the type was there until {until}. Name \
             every major a reader reads, as in `reads(1..=2 = reader)`",
            next.unwrap_or_default()
        )),
    }
}

/// `("Old")`, or `("other-crate/Type", until = 3, reads(1..=2 = reader))`.
pub struct Was {
    name: LitStr,
    moved: Option<(String, LitInt, Vec<ReadsThere>)>,
}

impl Parse for Was {
    fn parse(input: ParseStream) -> Result<Self> {
        let content;
        parenthesized!(content in input);
        let name: LitStr = content.parse()?;
        let text = name.value();
        let Some((package, bare)) = text.split_once('/') else {
            if content.is_empty() {
                return Ok(Self { name, moved: None });
            }
            return Err(content.error("a name of this crate takes nothing more"));
        };
        let mut until = None;
        let mut reads = Vec::new();
        while !content.is_empty() {
            content.parse::<Token![,]>()?;
            if content.is_empty() {
                break;
            }
            let word: Ident = content.parse()?;
            if word == "until" {
                content.parse::<Token![=]>()?;
                let major: LitInt = content.parse()?;
                major.base10_parse::<u32>()?;
                until = Some(major);
            } else if word == "reads" {
                let all;
                parenthesized!(all in content);
                reads = Punctuated::<ReadsThere, Token![,]>::parse_terminated(&all)?
                    .into_iter()
                    .collect();
            } else {
                return Err(syn::Error::new(word.span(), "expected `until` or `reads`"));
            }
        }
        let (Some(until), false) = (until, reads.is_empty()) else {
            return Err(syn::Error::new(
                name.span(),
                "a type of another crate needs `until = N`, the first major of that crate without \
                 it, and `reads(N = ...)` for each shape it had there. Nothing here can tell \
                 whether the shape is the same",
            ));
        };
        names_each(&reads, until.base10_parse()?)
            .map_err(|why| syn::Error::new(name.span(), why))?;
        Ok(Self {
            name: LitStr::new(bare, name.span()),
            moved: Some((package.to_owned(), until, reads)),
        })
    }
}

/// `gone("Name", reads(1 = reader)), gone("Other"), optional("Third")`.
pub struct Undefined {
    gone: Vec<(LitStr, Vec<Reads>)>,
    /// The types that only some builds define.
    optional: Vec<LitStr>,
}

impl Parse for Undefined {
    fn parse(input: ParseStream) -> Result<Self> {
        let mut gone = Vec::new();
        let mut optional = Vec::new();
        while !input.is_empty() {
            let word: Ident = input.parse()?;
            if word != "gone" && word != "optional" {
                return Err(syn::Error::new(
                    word.span(),
                    "expected `gone(\"Name\")` or `optional(\"Name\")`",
                ));
            }
            let content;
            parenthesized!(content in input);
            let name = content.parse()?;
            let has_more = content.parse::<Option<Token![,]>>()?.is_some() && !content.is_empty();
            let has_reads = has_more && word == "gone";
            let reads = if has_reads {
                let word: Ident = content.parse()?;
                if word != "reads" {
                    return Err(syn::Error::new(word.span(), "expected `reads(...)`"));
                }
                parse_reads(&content)?
            } else {
                Vec::new()
            };
            if word == "gone" {
                gone.push((name, reads));
            } else {
                optional.push(name);
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(Self { gone, optional })
    }
}

/// The registration of one item as a stored type.
pub fn item(name: &Ident, reads: &[Reads], was: &[Was], krate: &syn::Path) -> TokenStream {
    let reads = reads_tokens(reads, krate);
    let was = was.iter().map(|Was { name, moved }| {
        let moved = moved.as_ref().map_or_else(
            || quote!(::std::option::Option::None),
            |(package, until, reads)| {
                let reads = reads.iter().map(|ReadsThere { from, to, read }| {
                    quote!(#krate::stored::ReadsThere { from: #from, to: #to, read: #read })
                });
                quote!(::std::option::Option::Some(#krate::stored::MovedFrom {
                    package: #package, until: #until, reads: &[#(#reads),*],
                }))
            },
        );
        quote!(#krate::stored::Was { name: #name, moved: #moved })
    });
    quote! {
        #[cfg(not(target_arch = "wasm32"))]
        #krate::submit! {
            #krate::stored::StoredItem {
                entity_type: stringify!(#name),
                package: env!("CARGO_PKG_NAME"),
                shape: <#name as #krate::stored::Stored>::stored,
                reads: #reads,
                was: &[#(#was),*],
            }
        }
    }
}

/// The crate's file in the program, and the check of its version.
pub fn types(undefined: &Undefined, krate: &syn::Path) -> Result<TokenStream> {
    let folder = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    // It is in the program as the file has it. This only checks that it may be.
    checked_file(std::path::Path::new(&folder))
        .map_err(|why| syn::Error::new(Span::call_site(), why))?;
    let optional = &undefined.optional;
    let gone = undefined.gone.iter().map(|(name, reads)| {
        let reads = reads_tokens(reads, krate);
        quote!(#krate::stored::Gone { name: #name, reads: #reads })
    });
    Ok(quote! {
        #[cfg(not(target_arch = "wasm32"))]
        #krate::submit! {
            #krate::stored::StoredTypes {
                package: env!("CARGO_PKG_NAME"),
                version: env!("CARGO_PKG_VERSION"),
                text: include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/stored-types.txt")),
                gone: &[#(#gone),*],
                optional: &[#(#optional),*],
            }
        }
    })
}

/// Whether the crate in `folder` has a file that it may be built with.
fn checked_file(folder: &std::path::Path) -> std::result::Result<(), String> {
    let path = folder.join("stored-types.txt");
    let text = std::fs::read_to_string(&path).map_err(|error| {
        format!(
            "{}: {error}. Make an empty file there, and then run: MYKO_STORED_TYPES=write cargo \
             test --test stored_types",
            path.display()
        )
    })?;
    // Cargo writes this file into a package that it publishes.
    if folder.join(".cargo_vcs_info.json").exists() {
        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
        is_released(&text, &version)?;
    }
    Ok(())
}

/// Whether the file of a published crate has no open major. A later change
/// would be put into it, and the two builds would misread each other's rows.
///
/// The release checks this before it makes a tag. This is for a repository
/// whose release does not. A canary closes nothing: a store notes the form its
/// rows have, and keeps those that a later form does not read.
fn is_released(text: &str, version: &str) -> std::result::Result<(), String> {
    let is_open = text.lines().any(|line| line == "not released");
    let is_canary = version
        .split('+')
        .next()
        .is_some_and(|version| version.contains('-'));
    if is_open && !is_canary {
        return Err(
            "the newest major of stored-types.txt is not closed. A release runs this before it \
             stamps the version: MYKO_STORED_TYPES=release MYKO_STORED_TYPES_VERSION=1.2.3 cargo \
             test --workspace --test stored_types"
                .to_owned(),
        );
    }
    Ok(())
}

/// `#[stored_as("...", sample = value)]`: a form in words, and values whose
/// stored text shows it.
struct Stated {
    form: LitStr,
    samples: Vec<Expr>,
}

impl Parse for Stated {
    fn parse(input: ParseStream) -> Result<Self> {
        let form: LitStr = input.parse()?;
        let mut samples = Vec::new();
        while input.parse::<Option<Token![,]>>()?.is_some() && !input.is_empty() {
            let word: Ident = input.parse()?;
            if word != "sample" {
                return Err(syn::Error::new(word.span(), "expected `sample = value`"));
            }
            input.parse::<Token![=]>()?;
            samples.push(input.parse()?);
        }
        if samples.is_empty() {
            return Err(syn::Error::new(
                form.span(),
                "nothing can tell when a form in words is no longer so. Give a value of each form \
                 the type has, as in `#[stored_as(\"...\", sample = Span::new(1, 2))]`. The file \
                 records its stored text",
            ));
        }
        Ok(Self { form, samples })
    }
}

fn attribute<T: Parse>(attrs: &[syn::Attribute], name: &str) -> Result<Option<T>> {
    attrs
        .iter()
        .find(|attr| attr.path().is_ident(name))
        .map(syn::Attribute::parse_args)
        .transpose()
}

/// The form that `stated` gives a value of `ty`, which `with` writes when it
/// is there.
fn custom(
    stated: &Stated,
    ty: &TokenStream,
    with: Option<&ExprPath>,
    krate: &syn::Path,
) -> TokenStream {
    let Stated { form, samples } = stated;
    let samples = samples
        .iter()
        .map(|sample| text(&quote!(#sample), ty, with, krate));
    quote!(#krate::stored::Shapes::stated(#form, &[#(#samples),*]))
}

/// The stored text of `value`, of the type `ty`.
fn text(
    value: &TokenStream,
    ty: &TokenStream,
    with: Option<&ExprPath>,
    krate: &syn::Path,
) -> TokenStream {
    let written = with.map_or_else(
        || {
            quote!({
                use #krate::stored::ProbedValue as _;
                (&&<#krate::stored::Probe<#ty> as ::std::default::Default>::default())
                    .value(&value)
            })
        },
        |with| quote!(#with(&value, #krate::serde_json::value::Serializer).ok()),
    );
    quote!(#krate::stored::Shapes::text(|| {
        let value: #ty = #value;
        #written
    }))
}

fn unknown(what: &str, krate: &syn::Path) -> TokenStream {
    quote!(#krate::stored::Shapes::unknown(#what))
}

/// The form of a value of `ty`.
fn probe(ty: &syn::Type, krate: &syn::Path) -> TokenStream {
    quote!({
        use #krate::stored::Probed as _;
        (&&<#krate::stored::Probe<#ty> as ::std::default::Default>::default()).probed(shapes)
    })
}

pub fn derive(input: &DeriveInput, krate: &syn::Path) -> Result<TokenStream> {
    let name = &input.ident;
    let mut generics = input.generics.clone();
    for parameter in generics.type_params_mut() {
        parameter
            .bounds
            .push(syn::parse_quote!(#krate::stored::Stored));
    }
    let known = with_text(input, krate);
    if !known.is_empty() {
        generics.make_where_clause().predicates.extend(known);
    }
    let (impls, types, wheres) = generics.split_for_impl();
    let form = form(input, krate)?;
    Ok(quote! {
        #[automatically_derived]
        #[allow(deprecated)]
        impl #impls #krate::stored::Stored for #name #types #wheres {
            fn stored(shapes: &mut #krate::stored::Shapes) -> ::std::string::String {
                #form
            }
        }
    })
}

/// What a generic type needs so that the text of its defaults can be taken.
/// Serde needs the same of it.
fn with_text(input: &DeriveInput, krate: &syn::Path) -> Vec<syn::WherePredicate> {
    let parameters: BTreeSet<String> = input
        .generics
        .type_params()
        .map(|one| one.ident.to_string())
        .collect();
    if parameters.is_empty() {
        return Vec::new();
    }
    let has_default = |attrs: &[syn::Attribute]| {
        attrs
            .iter()
            .filter(|attr| attr.path().is_ident("serde"))
            .any(|attr| {
                attr.meta
                    .require_list()
                    .is_ok_and(|list| names(&list.tokens, &BTreeSet::from(["default".to_owned()])))
            })
    };
    let mut types = Vec::new();
    if has_default(&input.attrs) {
        types.push(quote!(Self));
    }
    let fields: Vec<_> = match &input.data {
        syn::Data::Struct(one) => one.fields.iter().collect(),
        syn::Data::Enum(one) => one.variants.iter().flat_map(|one| &one.fields).collect(),
        syn::Data::Union(_) => Vec::new(),
    };
    for field in fields.into_iter().filter(|field| has_default(&field.attrs)) {
        let ty = &field.ty;
        let ty = quote!(#ty);
        if names(&ty, &parameters) {
            types.push(ty);
        }
    }
    types
        .into_iter()
        .map(|ty| syn::parse_quote!(#ty: #krate::serde::Serialize))
        .collect()
}

/// Whether `tokens` hold one of the names in `any`.
fn names(tokens: &TokenStream, any: &BTreeSet<String>) -> bool {
    tokens.clone().into_iter().any(|token| match token {
        TokenTree::Ident(ident) => any.contains(&ident.to_string()),
        TokenTree::Group(group) => names(&group.stream(), any),
        _ => false,
    })
}

/// Tells two types of one path apart, such as those of two versions of a crate.
fn place(part: &str) -> TokenStream {
    quote!(::std::concat!(
        ::std::env!("CARGO_PKG_NAME"),
        "@",
        ::std::env!("CARGO_PKG_VERSION"),
        ":",
        ::std::file!(),
        ":",
        ::std::line!(),
        ":",
        ::std::column!(),
        " ",
        #part
    ))
}

fn form(input: &DeriveInput, krate: &syn::Path) -> Result<TokenStream> {
    if let Some(form) = attribute::<Stated>(&input.attrs, "stored_as")? {
        let form = custom(&form, &quote!(Self), None, krate);
        return Ok(quote!({ let _ = shapes; #form }));
    }
    let context = Ctxt::new();
    let container = ast::Container::from_ast(&context, input, Derive::Deserialize);
    context.check()?;
    let Some(container) = container else {
        return Ok(unknown("a type serde does not take", krate));
    };
    let attrs = &container.attrs;
    let same =
        |one: &syn::Type, two: &syn::Type| quote!(#one).to_string() == quote!(#two).to_string();
    let from = attrs.type_from().or_else(|| attrs.type_try_from());
    match (from, attrs.type_into()) {
        (Some(from), Some(into)) if same(from, into) => return Ok(probe(from, krate)),
        (None, None) if attrs.remote().is_none() => {}
        _ => {
            return Ok(unknown(
                "serde converts it to one type and from another. State the form with \
                 `#[stored_as(\"...\", sample = ...)]` on the type",
                krate,
            ));
        }
    }
    let name = input.ident.to_string();
    let path = quote!(::std::any::type_name::<Self>());
    let place = place("");
    let define = |head: TokenStream, parts: TokenStream| {
        quote! {
            shapes.define(#path, #place, #name, |shapes| {
                let _ = &shapes;
                let mut body = #krate::stored::Body::new(#head);
                #parts
                body
            })
        }
    };
    Ok(match &container.data {
        ast::Data::Struct(style, fields) => {
            if attrs.transparent() {
                let inner = fields.iter().find(|field| field.attrs.transparent());
                return inner.map_or_else(
                    || Ok(unknown("a transparent type without a field", krate)),
                    |field| part(field, krate),
                );
            }
            match (style, fields.as_slice()) {
                (ast::Style::Newtype, [field]) => {
                    let form = part(field, krate)?;
                    quote!(#krate::stored::Shapes::newtype(#form))
                }
                (ast::Style::Unit, _) => quote!("null".to_owned()),
                (ast::Style::Struct, _) => {
                    let mut head = Vec::new();
                    if attrs.deny_unknown_fields() {
                        head.push(quote!("no other fields".to_owned()));
                    }
                    let default = Default {
                        serde: attrs.default(),
                        attrs: &input.attrs,
                        ty: &quote!(Self),
                        with: None,
                    };
                    if let Some(default) = default.text(krate)? {
                        head.push(quote!(::std::format!("or {}", #default)));
                    }
                    let mut parts = named(fields, krate)?;
                    if let attr::TagType::Internal { tag } = attrs.tag() {
                        let written = attrs.name().serialize_name();
                        parts.extend(quote!(body.tag(#tag, #written);));
                    }
                    let head = quote!(&<[::std::string::String]>::join(&[#(#head),*], " "));
                    define(head, parts)
                }
                _ => {
                    let parts = positions(fields, krate)?;
                    define(quote!("tuple"), parts)
                }
            }
        }
        ast::Data::Enum(variants) => {
            let head = match attrs.tag() {
                attr::TagType::External => "enum".to_owned(),
                attr::TagType::Internal { tag } => format!("enum tagged {tag:?}"),
                attr::TagType::Adjacent { tag, content } => {
                    format!("enum tagged {tag:?} beside {content:?}")
                }
                attr::TagType::None => "enum without a tag".to_owned(),
            };
            let is_ordered = matches!(attrs.tag(), attr::TagType::None)
                || variants.iter().any(|variant| variant.attrs.untagged());
            let ordered = is_ordered.then(|| quote!(let mut body = body.ordered();));
            let variants = variants
                .iter()
                .map(|one| variant(one, krate))
                .collect::<Result<Vec<_>>>()?;
            define(quote!(#head), quote!(#ordered #(#variants)*))
        }
    })
}

/// What a type or a field takes when a row lacks it.
struct Default<'a> {
    serde: &'a attr::Default,
    attrs: &'a [syn::Attribute],
    ty: &'a TokenStream,
    /// What writes the field.
    with: Option<&'a ExprPath>,
}

impl Default<'_> {
    /// Gives the text of the value itself, so that another value is another
    /// shape, whatever it is that changed it.
    fn text(&self, krate: &syn::Path) -> Result<Option<TokenStream>> {
        let ty = self.ty;
        let value = match self.serde {
            attr::Default::None => return Ok(None),
            attr::Default::Default => quote!(<#ty as ::std::default::Default>::default()),
            attr::Default::Path(path) => quote!(#path()),
        };
        if let Some(says) = attribute::<LitStr>(self.attrs, "stored_default")? {
            return Ok(Some(quote!(::std::format!("varying {:?}", #says))));
        }
        Ok(Some(text(&value, ty, self.with, krate)))
    }
}

fn default_of(field: &ast::Field<'_>, krate: &syn::Path) -> Result<TokenStream> {
    let ty = field.ty;
    let default = Default {
        serde: field.attrs.default(),
        attrs: &field.original.attrs,
        ty: &quote!(#ty),
        with: field.attrs.serialize_with(),
    };
    Ok(default.text(krate)?.map_or_else(
        || quote!(::std::option::Option::None),
        |text| quote!(::std::option::Option::Some(#text)),
    ))
}

/// The form of one field.
fn part(field: &ast::Field<'_>, krate: &syn::Path) -> Result<TokenStream> {
    let with = field.attrs.serialize_with();
    if let Some(form) = attribute::<Stated>(&field.original.attrs, "stored_as")? {
        let ty = field.ty;
        return Ok(custom(&form, &quote!(#ty), with, krate));
    }
    if with.is_some() || field.attrs.deserialize_with().is_some() {
        return Ok(unknown(
            "a serde function of its own writes or reads it. State the form with \
             `#[stored_as(\"...\", sample = ...)]` on it",
            krate,
        ));
    }
    Ok(probe(field.ty, krate))
}

/// Each name besides `read` that a field or a variant goes by.
fn other_names<'a>(
    aliases: &'a BTreeSet<String>,
    read: &str,
    written: &'a str,
) -> BTreeSet<&'a str> {
    let mut names: BTreeSet<_> = aliases.iter().map(String::as_str).collect();
    names.insert(written);
    names.remove(read);
    names
}

/// The lines of named fields.
fn named(fields: &[ast::Field<'_>], krate: &syn::Path) -> Result<TokenStream> {
    let mut lines = Vec::new();
    for field in fields {
        let attrs = &field.attrs;
        if attrs.skip_serializing() && attrs.skip_deserializing() {
            continue;
        }
        let form = part(field, krate)?;
        if attrs.flatten() {
            lines.push(quote!({ let form = #form; body.flatten(&form); }));
            continue;
        }
        let read = attrs.name().deserialize_name();
        let written = attrs.name().serialize_name();
        let mut flags = String::new();
        if attrs.skip_serializing() {
            flags.push_str(", never written");
        }
        if attrs.skip_deserializing() {
            flags.push_str(", never read");
        }
        if read != written {
            flags.push_str(", written under another name");
        }
        let default = default_of(field, krate)?;
        let left_out = attrs.skip_serializing_if().map_or_else(
            || quote!(::std::option::Option::None),
            |when| {
                let when = quote!(#when).to_string().replace(' ', "");
                quote!(::std::option::Option::Some(#when))
            },
        );
        lines.push(quote!({
            let form = #form;
            let default: ::std::option::Option<::std::string::String> = #default;
            body.field(&#krate::stored::Field {
                name: #read, form: &form, default, left_out: #left_out, flags: #flags,
            });
        }));
        for alias in other_names(attrs.aliases(), read, written) {
            lines.push(quote!(body.alias(#alias, #read);));
        }
    }
    Ok(quote!(#(#lines)*))
}

/// The lines of fields without names, which are told by their place.
fn positions(fields: &[ast::Field<'_>], krate: &syn::Path) -> Result<TokenStream> {
    let lines = fields
        .iter()
        .filter(|field| !(field.attrs.skip_serializing() && field.attrs.skip_deserializing()))
        .enumerate()
        .map(|(at, field)| {
            let form = if field.attrs.skip_serializing_if().is_some() {
                unknown(
                    "it is left out of a row at times, and those after it then take its place",
                    krate,
                )
            } else {
                part(field, krate)?
            };
            let at = at.to_string();
            let default = default_of(field, krate)?;
            Ok(quote!({
                let form = #form;
                let default: ::std::option::Option<::std::string::String> = #default;
                body.field(&#krate::stored::Field {
                    name: #at, form: &form, default, left_out: ::std::option::Option::None,
                    flags: "",
                });
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(quote!(#(#lines)*))
}

fn variant(variant: &ast::Variant<'_>, krate: &syn::Path) -> Result<TokenStream> {
    let attrs = &variant.attrs;
    if attrs.skip_serializing() && attrs.skip_deserializing() {
        return Ok(quote!());
    }
    let form = if let Some(form) = attribute::<Stated>(&variant.original.attrs, "stored_as")? {
        custom(&form, &quote!(Self), None, krate)
    } else if attrs.serialize_with().is_some() || attrs.deserialize_with().is_some() {
        unknown(
            "a serde function of its own writes or reads the variant. State the form with \
             `#[stored_as(\"...\", sample = Self::...)]` on it",
            krate,
        )
    } else {
        match (&variant.style, variant.fields.as_slice()) {
            (ast::Style::Unit, _) => quote!("nothing".to_owned()),
            (ast::Style::Newtype, [field]) => part(field, krate)?,
            (style, fields) => {
                let lines = if matches!(style, ast::Style::Struct) {
                    named(fields, krate)?
                } else {
                    positions(fields, krate)?
                };
                if fields.iter().any(|field| field.attrs.flatten()) {
                    let name = variant.ident.to_string();
                    let place = place(&name);
                    quote!(shapes.define(
                        ::std::any::type_name::<Self>(), #place, #name, |shapes| {
                            let mut body = #krate::stored::Body::new("");
                            #lines
                            body
                        }
                    ))
                } else {
                    quote!({
                        let mut body = #krate::stored::Body::new("");
                        #lines
                        body.inline()
                    })
                }
            }
        }
    };
    let read = attrs.name().deserialize_name();
    let written = attrs.name().serialize_name();
    let mut flags = String::new();
    for (is_so, says) in [
        (attrs.other(), ", takes any other"),
        (attrs.untagged(), ", without a tag"),
        (attrs.skip_serializing(), ", never written"),
        (attrs.skip_deserializing(), ", never read"),
        (read != written, ", written under another name"),
    ] {
        if is_so {
            flags.push_str(says);
        }
    }
    let others = other_names(attrs.aliases(), read, written);
    Ok(quote! {
        { let form = #form; body.line(#read, &form, #flags); }
        #(body.alias(#others, #read);)*
    })
}

#[cfg(test)]
mod tests {
    use super::{ReadsThere, checked_file, is_released, names_each};

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "a test")]
    fn a_published_crate_has_no_open_major() -> std::io::Result<()> {
        let folder = std::env::temp_dir().join(format!("myko-published-{}", std::process::id()));
        std::fs::create_dir_all(&folder)?;
        let file = folder.join("stored-types.txt");
        assert!(checked_file(&folder).is_err());
        let open = "major 2\n\nat 2\nnot released\n";
        std::fs::write(&file, open)?;
        assert!(checked_file(&folder).is_ok());

        std::fs::write(folder.join(".cargo_vcs_info.json"), "{}")?;
        assert!(checked_file(&folder).is_err());
        for text in ["major 2\n\nat 2\nreleased in 7.0.0, sealed x\n", ""] {
            std::fs::write(&file, text)?;
            assert!(checked_file(&folder).is_ok());
        }
        assert!(is_released(open, "7.0.0-canary.1").is_ok());
        assert!(is_released(open, "7.0.0+build-1").is_err());
        std::fs::remove_dir_all(&folder)
    }

    #[test]
    fn a_reader_of_a_moved_type_names_every_major_once() {
        for (reads, until, may) in [
            (&[(1, 1)][..], 2, true),
            (&[(1, 1), (2, 4)], 5, true),
            (&[(0, 3)], 4, true),
            (&[(1, 1)], 3, false),
            (&[(1, 3)], 3, false),
            (&[(1, 1), (3, 3)], 4, false),
            (&[(1, 2), (2, 3)], 4, false),
            (&[(2, 2), (1, 1)], 2, false),
            (&[(2, 1)], 2, false),
            (&[], 1, false),
        ] {
            let reads: Vec<_> = reads
                .iter()
                .map(|(from, to)| ReadsThere {
                    from: *from,
                    to: *to,
                    read: syn::parse_quote!(reader),
                })
                .collect();
            assert_eq!(names_each(&reads, until).is_ok(), may, "{until}");
        }
    }
}
