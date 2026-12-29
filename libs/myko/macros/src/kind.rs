//! `transient` on `#[myko_item]`: no store gets a row of the type.
//!
//! Nothing else is said of the kind of a type. Where its rows are copied to
//! follows from the securable tree.

use proc_macro2::{Ident, TokenStream};
use quote::{format_ident, quote};
use syn::{Error, ItemStruct, Path, Result};

use crate::relationship::RelationshipInfo;

/// `transient`, at the word.
pub struct Transient(Ident);

/// What an item says of its kind, in tokens.
#[derive(Default)]
pub struct Stated {
    /// For the `Eventable` impl.
    pub constant: TokenStream,
    pub registration: TokenStream,
}

impl Transient {
    /// Takes `ident` when it is the word.
    pub fn named(ident: &Ident) -> Option<Self> {
        (ident == "transient").then(|| Self(ident.clone()))
    }

    pub fn expand(
        &self,
        item: &ItemStruct,
        relations: &RelationshipInfo,
        undoable: bool,
        krate: &Path,
    ) -> Result<Stated> {
        if undoable {
            return Err(Error::new(
                self.0.span(),
                "a transient row is in no history, so its type cannot be undoable",
            ));
        }
        let name = &item.ident;
        let name_str = name.to_string();
        let owned = owned_are_transient(name, relations, krate);
        Ok(Stated {
            constant: quote!(
                const TRANSIENT: bool = true;
            ),
            registration: quote! {
                #owned
                #krate::submit! {
                    #krate::item::TransientRegistration { entity_type: #name_str }
                }
            },
        })
    }
}

/// Refuses a transient type that owns a stored one. `#[owns_many(..)]`
/// removes the child with its parent, and no store has the parent.
fn owned_are_transient(name: &Ident, relations: &RelationshipInfo, krate: &Path) -> TokenStream {
    let children = relations.owns_many.iter().map(|it| &it.foreign_type);
    let checks = children
        .filter(|child| *child != &name.to_string())
        .map(|child| {
            let ty = format_ident!("{child}");
            let refusal = format!(
                "`{child}` is stored, and `{name}` owns it and is transient. No store has a \
                 `{name}`, so none removes the `{child}` with it. Make `{child}` transient, or \
                 name it without `#[owns_many(..)]`"
            );
            quote! {
                const _: () = assert!(
                    <#ty as #krate::item::Eventable>::TRANSIENT,
                    #refusal
                );
            }
        });
    quote!(#(#checks)*)
}

#[cfg(test)]
mod tests {
    use quote::quote;
    use syn::parse_quote;

    use crate::item::{ItemArgs, myko_item_impl};

    /// What the macro says to `#[myko_item(args)]` on `item`, as text.
    fn expanded(args: proc_macro2::TokenStream, item: syn::ItemStruct) -> String {
        match syn::parse2::<ItemArgs>(args) {
            Ok(args) => myko_item_impl(&args, item).to_string(),
            Err(error) => error.to_compile_error().to_string(),
        }
    }

    fn step() -> syn::ItemStruct {
        parse_quote! {
            pub struct Step {
                #[belongs_to(Plan)]
                pub plan_id: PlanId,
                #[owns_many(Mark)]
                pub marks: Vec<MarkId>,
                pub name: String,
            }
        }
    }

    #[test]
    fn a_word_that_is_gone_is_refused_with_what_to_say_now() {
        for (args, says) in [
            (quote!(shared(root)), "`securable`"),
            (quote!(shared(below = plan_id)), "`#[securable_via"),
            (quote!(local), "says nothing"),
            (quote!(transient, undoable), "cannot be undoable"),
            (quote!(undoable, transient), "cannot be undoable"),
            (quote!(transient, transient), "once"),
        ] {
            let text = args.to_string();
            let said = expanded(args, step());
            assert!(
                said.contains("compile_error") && said.contains(says),
                "{text}: {said}"
            );
        }
    }

    #[test]
    fn only_a_transient_type_registers_its_kind() {
        let said = expanded(quote!(), step());
        assert!(!said.contains("TransientRegistration"), "{said}");
        assert!(!said.contains("compile_error"), "{said}");
        let said = expanded(quote!(transient), step());
        assert!(said.contains("TransientRegistration"), "{said}");
        assert!(said.contains("Mark as"), "{said}");
        assert!(!said.contains("compile_error"), "{said}");
    }
}
