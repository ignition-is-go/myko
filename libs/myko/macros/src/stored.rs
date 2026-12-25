//! The stored form of a type, from its definition, and a crate's file of them.

use std::collections::BTreeSet;

use proc_macro2::{Span, TokenStream};
use quote::quote;
use serde_derive_internals::{Ctxt, Derive, ast, attr};
use syn::{
    DeriveInput, ExprPath, Ident, LitInt, LitStr, Result, Token, parenthesized,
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

/// `("Old")`, or `("other-crate/Type", until = 3, reads(2 = reader))`.
pub struct Was {
    name: LitStr,
    moved: Option<(String, LitInt, Vec<Reads>)>,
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
                reads = parse_reads(&content)?;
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
        Ok(Self {
            name: LitStr::new(bare, name.span()),
            moved: Some((package.to_owned(), until, reads)),
        })
    }
}

/// `gone("Name", reads(1 = reader)), gone("Other")`.
pub struct AllGone(Vec<(LitStr, Vec<Reads>)>);

impl Parse for AllGone {
    fn parse(input: ParseStream) -> Result<Self> {
        let mut all = Vec::new();
        while !input.is_empty() {
            let word: Ident = input.parse()?;
            if word != "gone" {
                return Err(syn::Error::new(word.span(), "expected `gone(\"Name\")`"));
            }
            let content;
            parenthesized!(content in input);
            let name = content.parse()?;
            let has_reads = content.parse::<Option<Token![,]>>()?.is_some() && !content.is_empty();
            let reads = if has_reads {
                let word: Ident = content.parse()?;
                if word != "reads" {
                    return Err(syn::Error::new(word.span(), "expected `reads(...)`"));
                }
                parse_reads(&content)?
            } else {
                Vec::new()
            };
            all.push((name, reads));
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(Self(all))
    }
}

/// The registration of one item as a stored type.
pub fn item(name: &Ident, reads: &[Reads], was: &[Was], krate: &syn::Path) -> TokenStream {
    let reads = reads_tokens(reads, krate);
    let was = was.iter().map(|Was { name, moved }| {
        let moved = moved.as_ref().map_or_else(
            || quote!(::std::option::Option::None),
            |(package, until, reads)| {
                let reads = reads_tokens(reads, krate);
                quote!(::std::option::Option::Some(#krate::stored::MovedFrom {
                    package: #package, until: #until, reads: #reads,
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
pub fn types(gone: &AllGone, krate: &syn::Path) -> Result<TokenStream> {
    let fail = |why: String| syn::Error::new(Span::call_site(), why);
    let folder = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let path = std::path::Path::new(&folder).join("stored-types.txt");
    let text = std::fs::read_to_string(&path).map_err(|error| {
        fail(format!(
            "{}: {error}. Make an empty file there, and then run: MYKO_STORED_TYPES=write cargo \
             test --test stored_types",
            path.display()
        ))
    })?;
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    // Who runs the command to repair the file must be able to build it.
    if std::env::var_os("MYKO_STORED_TYPES").is_none() {
        may_release(&text, &version).map_err(fail)?;
    }
    let gone = gone.0.iter().map(|(name, reads)| {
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
            }
        }
    })
}

/// Whether a crate at `version` may hold the newest major of its file, which
/// was made on the version that the file names.
fn may_release(text: &str, version: &str) -> std::result::Result<(), String> {
    let line = |word: &str| text.lines().find_map(|line| line.strip_prefix(word));
    let (Some(opened), Some(major)) = (line("opened on "), line("major ")) else {
        return Ok(());
    };
    let numbers = |version: &str| {
        let plain = version.split(['-', '+']).next().unwrap_or_default();
        let mut parts = plain.split('.').map(|part| part.parse().unwrap_or(0_u32));
        (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
    };
    let (was, now) = (numbers(opened), numbers(version));
    let breaks = now.0 > was.0 || was.0 == 0 && now > was;
    if opened == version || opened.contains('-') || breaks {
        return Ok(());
    }
    Err(format!(
        "a stored type changed since {opened}, and {version} is no breaking release. A build of \
         {opened} would misread the rows of this one. Release it as a breaking change. If \
         {version} went out without the change, run: MYKO_STORED_TYPES=write cargo test --test \
         stored_types (stored-types.txt, major {major})"
    ))
}

/// The text of `#[stored_as("...")]`.
fn stated(attrs: &[syn::Attribute]) -> Result<Option<LitStr>> {
    attrs
        .iter()
        .find(|attr| attr.path().is_ident("stored_as"))
        .map(syn::Attribute::parse_args)
        .transpose()
}

fn custom(form: &LitStr) -> TokenStream {
    quote!(::std::format!("custom {:?}", #form))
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

fn form(input: &DeriveInput, krate: &syn::Path) -> Result<TokenStream> {
    if let Some(form) = stated(&input.attrs)? {
        let form = custom(&form);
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
                "serde converts it to one type and from another",
                krate,
            ));
        }
    }
    let name = input.ident.to_string();
    let path = quote!(::std::any::type_name::<Self>());
    let define = |head: &str, parts: TokenStream| {
        quote! {
            shapes.define(#path, #name, |shapes| {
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
                (ast::Style::Newtype, [field]) => part(field, krate)?,
                (ast::Style::Unit, _) => quote!("null".to_owned()),
                (ast::Style::Struct, _) => {
                    let mut head = String::new();
                    if attrs.deny_unknown_fields() {
                        head.push_str("no other fields");
                    }
                    if let Some(default) = defaulted(attrs.default()) {
                        head.push_str(&default);
                    }
                    define(head.trim(), named(fields, krate)?)
                }
                _ => {
                    let parts = positions(fields, krate)?;
                    define("tuple", parts)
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
            define(&head, quote!(#ordered #(#variants)*))
        }
    })
}

/// What a value takes when it is missing.
fn defaulted(default: &attr::Default) -> Option<String> {
    match default {
        attr::Default::None => None,
        attr::Default::Default => Some(" or default".to_owned()),
        attr::Default::Path(path) => Some(format!(
            " or {:?}",
            quote!(#path).to_string().replace(' ', "")
        )),
    }
}

/// The form of one field.
fn part(field: &ast::Field<'_>, krate: &syn::Path) -> Result<TokenStream> {
    if let Some(form) = stated(&field.original.attrs)? {
        return Ok(custom(&form));
    }
    if field.attrs.serialize_with().is_some() || field.attrs.deserialize_with().is_some() {
        return Ok(unknown("a field with a serde function of its own", krate));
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
        let mut flags = defaulted(attrs.default()).unwrap_or_default();
        if attrs.skip_serializing() {
            flags.push_str(", never written");
        }
        if attrs.skip_deserializing() {
            flags.push_str(", never read");
        }
        if read != written {
            flags.push_str(", written under another name");
        }
        lines.push(quote!({ let form = #form; body.line(#read, &form, #flags); }));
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
            let form = part(field, krate)?;
            let at = at.to_string();
            let default = defaulted(field.attrs.default()).unwrap_or_default();
            Ok(quote!({ let form = #form; body.line(#at, &form, #default); }))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(quote!(#(#lines)*))
}

fn variant(variant: &ast::Variant<'_>, krate: &syn::Path) -> Result<TokenStream> {
    let attrs = &variant.attrs;
    if attrs.skip_serializing() && attrs.skip_deserializing() {
        return Ok(quote!());
    }
    let form = if let Some(form) = stated(&variant.original.attrs)? {
        custom(&form)
    } else if attrs.serialize_with().is_some() || attrs.deserialize_with().is_some() {
        unknown("a variant with a serde function of its own", krate)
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
                quote!({
                    let mut body = #krate::stored::Body::default();
                    #lines
                    body.inline()
                })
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
    use super::may_release;

    #[test]
    fn a_changed_type_goes_out_in_a_breaking_release_only() {
        for (opened, version, may) in [
            ("6.2.0", "6.2.0", true),
            ("6.2.0", "6.3.0", false),
            ("6.2.0", "6.2.1", false),
            ("6.2.0", "7.0.0", true),
            ("6.2.0", "7.0.0-canary.1", true),
            ("0.9.6", "0.9.7", false),
            ("0.9.6", "0.10.0", true),
            ("0.9.6", "1.0.0", true),
            ("4.0.0-canary.175", "4.0.0-canary.176", true),
        ] {
            let text = format!("# about\n\nmajor 7\nopened on {opened}\n\nat 7\n");
            assert_eq!(
                may_release(&text, version).is_ok(),
                may,
                "{opened} {version}"
            );
        }
        assert!(may_release("major 7\n\nat 7\n", "6.2.1").is_ok());
        assert!(may_release("", "1.0.0").is_ok());
    }
}
