//! Row-access declarations on `#[myko_item]`: `securable`, `row_rule = f`,
//! `#[securable_via(Join, child_field -> parent_field)]` on the type, and
//! `#[securable_via(Parent)]` on a field.
use proc_macro2::TokenStream;
use quote::quote;
use syn::{Ident, ItemStruct, Path, Token, parse::ParseStream};

const ON_A_TYPE: &str = "on a type, `#[securable_via(Join, child_field -> parent_field)]` names \
                         a join. To name a parent by a field of this type, put \
                         `#[securable_via(Parent)]` on that field";

const ON_A_FIELD: &str = "on a field, `#[securable_via(Parent)]` names the type of the row whose \
                          id the field holds. A join is named on the type: \
                          `#[securable_via(Join, child_field -> parent_field)]`";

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

/// Removes every `#[securable_via(Parent)]` from the fields of `input` and
/// returns their registrations: the row that the field names is a parent in
/// the securable tree, and nothing is removed with it.
fn take_links(input: &mut ItemStruct, krate: &Path) -> syn::Result<TokenStream> {
    let name = input.ident.clone();
    let entity_type = name.to_string();
    let mut out = TokenStream::new();
    let syn::Fields::Named(fields) = &mut input.fields else {
        return Ok(out);
    };
    for field in &mut fields.named {
        let mut attrs = Vec::new();
        for attr in std::mem::take(&mut field.attrs) {
            if !attr.path().is_ident("securable_via") {
                attrs.push(attr);
                continue;
            }
            let parent: Path = attr
                .parse_args()
                .map_err(|_| syn::Error::new_spanned(&attr, ON_A_FIELD))?;
            let Some(ident) = &field.ident else {
                continue;
            };
            let field_json = crate::relationship::to_camel_case(&ident.to_string());
            let id = if crate::relationship::is_option_type(&field.ty) {
                quote!(.and_then(|e| e.#ident.as_ref().map(|id| std::sync::Arc::<str>::from(&**id))))
            } else {
                quote!(.map(|e| std::sync::Arc::<str>::from(&*e.#ident)))
            };
            out.extend(quote! {
                #krate::submit! {
                    #krate::relationship::SecurableLinkRegistration {
                        entity_type: #entity_type,
                        parent_type: <#parent as #krate::item::Eventable>::ENTITY_NAME_STATIC,
                        fk_field_json: #field_json,
                        extract_fk: |item: &dyn std::any::Any| -> Option<std::sync::Arc<str>> {
                            item.downcast_ref::<#name>()#id
                        },
                    }
                }
            });
        }
        field.attrs = attrs;
    }
    Ok(out)
}

/// Removes every `#[securable_via(..)]` from `input`, on the type and on its
/// fields, and returns their registrations.
pub fn take_securable_via(input: &mut ItemStruct, krate: &Path) -> syn::Result<TokenStream> {
    let entity_type = input.ident.to_string();
    let mut out = take_links(input, krate)?;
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
        } = attr
            .parse_args_with(parse_via)
            .map_err(|_| syn::Error::new_spanned(&attr, ON_A_TYPE))?;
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
