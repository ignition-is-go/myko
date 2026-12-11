//! Row-access declarations on `#[myko_item]`: `securable`, `row_rule = f`,
//! and `#[securable_via(Join, child_field -> parent_field)]`.
use proc_macro2::TokenStream;
use quote::quote;
use syn::{Ident, ItemStruct, Path, Token, parse::ParseStream};

struct Via {
    join: Path,
    child: Ident,
    parent: Ident,
}

fn parse_via(input: ParseStream) -> syn::Result<Via> {
    let join = input.parse()?;
    input.parse::<Token![,]>()?;
    let child = input.parse()?;
    input.parse::<Token![->]>()?;
    let parent = input.parse()?;
    Ok(Via {
        join,
        child,
        parent,
    })
}

fn field_extractor(join: &Path, field: &Ident) -> TokenStream {
    quote! {
        |item: &dyn std::any::Any| -> Option<std::sync::Arc<str>> {
            item.downcast_ref::<#join>()
                .map(|e| std::sync::Arc::<str>::from(&*e.#field))
        }
    }
}

/// Removes every `#[securable_via(..)]` from `input` and returns their registrations.
pub fn take_securable_via(input: &mut ItemStruct, krate: &Path) -> syn::Result<TokenStream> {
    let entity_type = input.ident.to_string();
    let mut out = TokenStream::new();
    let mut attrs = Vec::new();
    for attr in std::mem::take(&mut input.attrs) {
        if !attr.path().is_ident("securable_via") {
            attrs.push(attr);
            continue;
        }
        let Via {
            join,
            child,
            parent,
        } = attr.parse_args_with(parse_via)?;
        let parent_json = crate::relationship::to_camel_case(&parent.to_string());
        let child_fk = field_extractor(&join, &child);
        let parent_fk = field_extractor(&join, &parent);
        out.extend(quote! {
            #krate::submit! {
                #krate::relationship::SecurableViaRegistration {
                    entity_type: #entity_type,
                    via_type: <#join as #krate::item::Eventable>::ENTITY_NAME_STATIC,
                    child_fk: #child_fk,
                    parent_fk: #parent_fk,
                    parent_fk_json: #parent_json,
                }
            }
        });
    }
    input.attrs = attrs;
    Ok(out)
}

pub fn item_registrations(
    name: &Ident,
    securable: bool,
    row_rule: Option<&syn::ExprPath>,
    krate: &Path,
) -> TokenStream {
    let entity_type = name.to_string();
    let securable = securable.then(|| {
        quote! {
            #krate::submit! {
                #krate::relationship::SecurableRegistration { entity_type: #entity_type }
            }
        }
    });
    let rule = row_rule.map(|rule| {
        quote! {
            #krate::submit! {
                #krate::relationship::RowRuleRegistration {
                    entity_type: #entity_type,
                    // A row of another type cannot satisfy this rule: fail closed.
                    rule: |row, action, who| {
                        row.downcast_ref::<#name>().is_some_and(|row| #rule(row, action, who))
                    },
                }
            }
        }
    });
    quote!(#securable #rule)
}
