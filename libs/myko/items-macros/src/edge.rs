//! `#[myko_edge(From => To, preset)]` on the struct an edge carries.

use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{
    Ident, ItemStruct, LitStr, Path, Token,
    parse::{Parse, ParseStream},
};

pub struct EdgeArguments {
    items: Path,
    from: Path,
    to: Path,
    preset: Ident,
    type_name: Option<LitStr>,
}

impl Parse for EdgeArguments {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        // NOTE(ts): a crate that re-exports this macro says where it re-exports
        // `myko_items`, because its users do not depend on `myko_items` by name.
        let items = if input.peek(Token![@]) {
            input.parse::<Token![@]>()?;
            let items = input.parse()?;
            input.parse::<Token![;]>()?;
            items
        } else {
            syn::parse_quote!(::myko_items)
        };
        let from = input.parse()?;
        input.parse::<Token![=>]>()?;
        let to = input.parse()?;
        input.parse::<Token![,]>()?;
        let preset: Ident = input.parse()?;
        let preset = match preset.to_string().as_str() {
            "contains" => Ident::new("Contains", preset.span()),
            "member" => Ident::new("Member", preset.span()),
            "refers" => Ident::new("Refers", preset.span()),
            _ => {
                return Err(syn::Error::new(
                    preset.span(),
                    "expected the preset `contains`, `member`, or `refers`",
                ));
            }
        };
        let mut type_name = None;
        while !input.is_empty() {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            let argument: Ident = input.parse()?;
            if argument != "type_name" {
                return Err(syn::Error::new(
                    argument.span(),
                    "expected `type_name = \"...\"`",
                ));
            }
            if type_name.is_some() {
                return Err(syn::Error::new(argument.span(), "duplicate `type_name`"));
            }
            input.parse::<Token![=]>()?;
            type_name = Some(input.parse()?);
        }
        Ok(Self {
            items,
            from,
            to,
            preset,
            type_name,
        })
    }
}

pub fn expand(arguments: EdgeArguments, edge: &ItemStruct) -> syn::Result<TokenStream2> {
    let EdgeArguments {
        items,
        from,
        to,
        preset,
        type_name,
    } = arguments;
    if !edge.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &edge.generics,
            "an edge type cannot be generic",
        ));
    }
    let name = &edge.ident;
    let type_name = type_name.map_or_else(
        || quote!(concat!(env!("CARGO_CRATE_NAME"), "::", stringify!(#name))),
        |pinned| quote!(#pinned),
    );
    let (derives, to_payload, from_payload) = if edge.fields.is_empty() {
        (
quote!(#[derive(Clone, Debug, PartialEq, Eq)]),
            quote!(Ok(#items::entry::Payload::empty())),
            quote!(Ok(Self {})),
        )
    } else {
        let serde = quote!(#items::serde).to_string().replace(' ', "");
        (
            quote! {
                #[derive(Clone, Debug, PartialEq, #items::serde::Serialize, #items::serde::Deserialize)]
                #[allow(clippy::derive_partial_eq_without_eq)]
                #[serde(crate = #serde, rename_all = "camelCase")]
            },
            quote! {
                #items::bytes::compact(|| #items::serde_json::to_vec(self))
                    .map(#items::entry::Payload::new)
            },
            quote!(#items::serde_json::from_slice(payload.as_bytes())),
        )
    };
    Ok(quote! {
        #derives
        #edge

        impl #items::edge::MykoEdge for #name {
            type From = #from;
            type To = #to;

            const TYPE: #items::entry::TypeName = #items::entry::TypeName::new(#type_name);
            const PRESET: #items::edge::EdgePreset = #items::edge::EdgePreset::#preset;

            fn to_payload(
                &self,
            ) -> ::std::result::Result<#items::entry::Payload, #items::serde_json::Error> {
                #to_payload
            }

            #[allow(unused_variables)]
            fn from_payload(
                payload: &#items::entry::Payload,
            ) -> ::std::result::Result<Self, #items::serde_json::Error> {
                #from_payload
            }
        }

        #[cfg(not(target_arch = "wasm32"))]
        #items::inventory::submit! {
            #items::edge::EdgeDeclaration::of::<#name>()
        }
    })
}
