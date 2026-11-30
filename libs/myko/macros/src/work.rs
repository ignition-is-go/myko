//! `#[myko_work(list = View)]` on the struct that names a kind of work.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{
    Ident, ItemStruct, LitStr, Path, Token,
    parse::{Parse, ParseStream},
};

pub struct WorkArguments {
    list: Path,
    type_name: Option<LitStr>,
}

impl Parse for WorkArguments {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut list = None;
        let mut type_name = None;
        while !input.is_empty() {
            let argument: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            if argument == "list" && list.is_none() {
                list = Some(input.parse()?);
            } else if argument == "type_name" && type_name.is_none() {
                type_name = Some(input.parse()?);
            } else {
                return Err(syn::Error::new(
                    argument.span(),
                    "expected `list = View` once, and optionally `type_name = \"...\"` once",
                ));
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(Self {
            list: list.ok_or_else(|| input.error("missing `list = View`"))?,
            type_name,
        })
    }
}

pub fn expand(arguments: WorkArguments, work: &ItemStruct, krate: &Path) -> TokenStream {
    let WorkArguments { list, type_name } = arguments;
    if !work.generics.params.is_empty() {
        return syn::Error::new_spanned(&work.generics, "a work type cannot be generic")
            .to_compile_error();
    }
    let name = &work.ident;
    let type_name = type_name.map_or_else(
        || quote!(concat!(env!("CARGO_CRATE_NAME"), "::", stringify!(#name))),
        |pinned| quote!(#pinned),
    );
    quote! {
        #work

        impl #krate::Work for #name {
            type Item = <#krate::RowOf<Self> as #krate::WorkRow>::Item;
            type List = #list;

            const TYPE: #krate::TypeName = #krate::TypeName::new(#type_name);
        }
    }
}
