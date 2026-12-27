//! Which rows of a type leave the node: `shared(root)`,
//! `shared(below = field)`, `local` and `transient` on `#[myko_item]`.

use proc_macro2::{Ident, TokenStream};
use quote::{format_ident, quote};
use syn::{Error, Path, Result, Token, parenthesized, parse::ParseStream};

use crate::relationship::RelationshipInfo;

pub enum Kind {
    SharedRoot,
    /// Under the root of the row that this field names.
    SharedBelow(Ident),
    Local,
    Transient(Ident),
}

/// What an item says of its kind, in tokens.
#[derive(Default)]
pub struct Stated {
    /// For the `Eventable` impl.
    pub shared_root: TokenStream,
    pub registration: TokenStream,
}

const SHARED_FORMS: &str = "say where the root is: `shared(root)` for a type whose rows are \
                            roots, or `shared(below = field)` with the relation that leads to one";

impl Kind {
    pub fn is_named(ident: &Ident) -> bool {
        ident == "shared" || ident == "local" || ident == "transient"
    }

    /// Parses what follows `ident`, which [`Self::is_named`] took.
    pub fn parse(ident: &Ident, input: ParseStream) -> Result<Self> {
        if ident == "local" {
            return Ok(Self::Local);
        }
        if ident == "transient" {
            return Ok(Self::Transient(ident.clone()));
        }
        if !input.peek(syn::token::Paren) {
            return Err(Error::new(ident.span(), SHARED_FORMS));
        }
        let content;
        parenthesized!(content in input);
        let at: Ident = content
            .parse()
            .map_err(|_| Error::new(ident.span(), SHARED_FORMS))?;
        let kind = if at == "root" {
            Self::SharedRoot
        } else if at == "below" {
            content.parse::<Token![=]>()?;
            Self::SharedBelow(content.parse()?)
        } else {
            return Err(Error::new(at.span(), SHARED_FORMS));
        };
        if content.is_empty() {
            Ok(kind)
        } else {
            Err(content.error("a shared type names one way to its root"))
        }
    }

    pub fn expand(
        &self,
        name: &Ident,
        relations: &RelationshipInfo,
        undoable: bool,
        krate: &Path,
    ) -> Result<Stated> {
        let name_str = name.to_string();
        let removals = self.removals(name, relations, krate);
        let (kind, shared_root) = match self {
            Self::Local => (quote!(Local), quote!()),
            Self::Transient(at) => {
                if undoable {
                    return Err(Error::new(
                        at.span(),
                        "a transient row is in no history, so its type cannot be undoable",
                    ));
                }
                (
                    quote!(Transient),
                    quote!(
                        const TRANSIENT: bool = true;
                    ),
                )
            }
            Self::SharedRoot => (
                quote!(Shared(#krate::item::SharedAt::Root)),
                quote!(const SHARED_ROOT: Option<&'static str> = Some(#name_str);),
            ),
            Self::SharedBelow(field) => {
                let (parent, field_json) = parent_of(name, field, relations)?;
                let parent_ident = format_ident!("{parent}");
                let refusal = format!(
                    "`{name}` is shared below `{parent}`, and `{parent}` is not shared. Declare \
                     `{parent}` as `shared(..)`, or `{name}` as `local`"
                );
                (
                    quote!(Shared(#krate::item::SharedAt::Below {
                        parent: #parent,
                        field: #field_json,
                    })),
                    quote! {
                        const SHARED_ROOT: Option<&'static str> =
                            match <#parent_ident as #krate::item::Eventable>::SHARED_ROOT {
                                Some(root) => Some(root),
                                None => panic!(#refusal),
                            };
                    },
                )
            }
        };
        Ok(Stated {
            shared_root,
            registration: quote! {
                // Asked here, so that it is computed though nobody reads it.
                const _: Option<&'static str> = <#name as #krate::item::Eventable>::SHARED_ROOT;
                #removals
                #krate::submit! {
                    #krate::item::TypeKindRegistration {
                        entity_type: #name_str,
                        kind: #krate::item::TypeKind::#kind,
                    }
                }
            },
        })
    }
}

impl Kind {
    /// Refuses a parent whose removal removes a row that it must not take
    /// along. `#[belongs_to(..)]` and `#[owns_many(..)]` remove the child with
    /// the parent. A relation that only names a row removes nothing.
    ///
    /// A shared row goes with a parent under the same root only: a node that
    /// copies the root has both, or neither. A stored row does not go with a
    /// transient parent, which no store has.
    fn removals(&self, name: &Ident, relations: &RelationshipInfo, krate: &Path) -> TokenStream {
        let is_transient = matches!(self, Self::Transient(_));
        let is_shared = matches!(self, Self::SharedRoot | Self::SharedBelow(_));
        let mut checks = Vec::new();
        let belongs = relations.belongs_to.iter().map(|it| &it.foreign_type);
        let ensures = relations
            .ensure_for_fields
            .iter()
            .map(|it| &it.foreign_type);
        if matches!(self, Self::SharedRoot)
            && let Some(parent) = belongs.clone().chain(ensures.clone()).next()
        {
            let refusal = format!(
                "each `{name}` is a root of its own, and one that goes with a `{parent}` would go \
                 with a row under another root. Name it without the relation, or share `{name}` \
                 below it"
            );
            return Error::new(name.span(), refusal).to_compile_error();
        }
        for parent in ensures {
            if !is_shared || parent == &name.to_string() {
                continue;
            }
            let ty = format_ident!("{parent}");
            let refusal = format!(
                "`{name}` is shared and is made for each `{parent}`, whose removal removes it. \
                 `{parent}` is not shared under the same root, so a node could hold one without \
                 the other. Share `{parent}` under that root, or make `{name}` local"
            );
            checks.push(under_one_root(name, &ty, &refusal, krate));
        }
        for parent in belongs {
            if parent == &name.to_string() {
                continue;
            }
            let ty = format_ident!("{parent}");
            if is_shared {
                let refusal = format!(
                    "`{name}` is shared and belongs to `{parent}`, whose removal removes it. \
                     `{parent}` is not shared under the same root, so a node could hold one \
                     without the other. Share `{parent}` under that root, name it without \
                     `#[belongs_to(..)]`, or make `{name}` local"
                );
                checks.push(under_one_root(name, &ty, &refusal, krate));
            }
            if !is_transient {
                let refusal = format!(
                    "`{name}` is stored and belongs to `{parent}`, which is transient. No store \
                     has a `{parent}`, so none removes the `{name}` with it. Make `{name}` \
                     transient, or name `{parent}` without `#[belongs_to(..)]`"
                );
                checks.push(quote! {
                    const _: () = assert!(
                        !<#ty as #krate::item::Eventable>::TRANSIENT,
                        #refusal
                    );
                });
            }
        }
        checks.extend(self.removals_of_owned(name, relations, krate));
        quote!(#(#checks)*)
    }

    /// The same for the rows that this type owns.
    fn removals_of_owned(
        &self,
        name: &Ident,
        relations: &RelationshipInfo,
        krate: &Path,
    ) -> Vec<TokenStream> {
        let is_transient = matches!(self, Self::Transient(_));
        let mut checks = Vec::new();
        for child in relations.owns_many.iter().map(|it| &it.foreign_type) {
            if child == &name.to_string() {
                continue;
            }
            let ty = format_ident!("{child}");
            let refusal = format!(
                "`{child}` is shared, and `{name}` owns it, so its removal removes the \
                 `{child}`. `{name}` is not shared under the same root, so a node could hold \
                 one without the other. Share `{name}` under that root, or make `{child}` local"
            );
            checks.push(quote! {
                const _: () = assert!(
                    <#ty as #krate::item::Eventable>::SHARED_ROOT.is_none()
                        || #krate::item::same_root(
                            <#ty as #krate::item::Eventable>::SHARED_ROOT,
                            <#name as #krate::item::Eventable>::SHARED_ROOT,
                        ),
                    #refusal
                );
            });
            if is_transient {
                let refusal = format!(
                    "`{child}` is stored, and `{name}` owns it and is transient. No store has \
                     a `{name}`, so none removes the `{child}` with it. Make `{child}` \
                     transient, or name it without `#[owns_many(..)]`"
                );
                checks.push(quote! {
                    const _: () = assert!(
                        <#ty as #krate::item::Eventable>::TRANSIENT,
                        #refusal
                    );
                });
            }
        }
        checks
    }
}

/// A check that both types are shared under one root type.
fn under_one_root(name: &Ident, ty: &Ident, refusal: &str, krate: &Path) -> TokenStream {
    quote! {
        const _: () = assert!(
            #krate::item::same_root(
                <#name as #krate::item::Eventable>::SHARED_ROOT,
                <#ty as #krate::item::Eventable>::SHARED_ROOT,
            ),
            #refusal
        );
    }
}

/// The type that `field` names, and the field's name in JSON.
fn parent_of<'a>(
    name: &Ident,
    field: &Ident,
    relations: &'a RelationshipInfo,
) -> Result<(&'a str, &'a str)> {
    let refuse = |why: String| Error::new(field.span(), why);
    let mut parents = relations
        .belongs_to
        .iter()
        .map(|it| (&it.field_name, &it.foreign_type, &it.field_name_json))
        .chain(
            relations
                .ensure_for_fields
                .iter()
                .map(|it| (&it.field_name, &it.foreign_type, &it.field_name_json)),
        )
        .filter(|(at, ..)| field == at.as_str());
    let Some((_, parent, field_json)) = parents.next() else {
        return Err(refuse(format!(
            "`{field}` is no relation. Name a field with `#[belongs_to(..)]` or \
             `#[ensure_for(..)]`"
        )));
    };
    if let Some((_, other, _)) = parents.find(|(_, other, _)| *other != parent) {
        return Err(refuse(format!(
            "`{field}` names two parents, `{parent}` and `{other}`"
        )));
    }
    if name == parent.as_str() {
        return Err(refuse(format!(
            "a `{name}` below a `{name}` never reaches a root. Name the relation that leads to one"
        )));
    }
    let optional = relations
        .belongs_to
        .iter()
        .any(|it| field == it.field_name.as_str() && it.is_optional);
    if optional {
        return Err(refuse(format!(
            "`{field}` can be empty, and a row without a parent has no root. Make the field \
             required, or name another relation"
        )));
    }
    Ok((parent, field_json))
}

/// Refuses an edge with a unique pair of ends whose type is shared. Two nodes
/// can each make the pair.
pub fn refuse_shared_pair(edge_type: &syn::Type, krate: &Path) -> TokenStream {
    quote! {
        const _: () = assert!(
            !matches!(
                <#edge_type as #krate::graph::GraphEdge>::PAIR_POLICY,
                #krate::graph::PairPolicy::Unique
            ) || <#edge_type as #krate::item::Eventable>::SHARED_ROOT.is_none(),
            "a shared edge cannot have a unique pair of ends: two nodes can each make the pair. \
             Allow parallel edges, or make the type local"
        );
    }
}

/// Refuses a shared edge that goes with an end that another node can lack.
pub fn refuse_far_ends(edge_type: &syn::Type, krate: &Path) -> TokenStream {
    let ends = [("A", "A_DELETE"), ("B", "B_DELETE")].map(|(end, policy)| {
        let (end, policy) = (format_ident!("{end}"), format_ident!("{policy}"));
        quote! {
            const _: () = assert!(
                #krate::item::edge_goes_with(
                    <#edge_type as #krate::item::Eventable>::SHARED_ROOT,
                    <#edge_type as #krate::graph::GraphEdge>::#policy,
                    <<<#edge_type as #krate::graph::GraphEdge>::Ends
                        as #krate::graph::TypedEdgeEnds>::#end
                        as #krate::graph::EndpointSpec>::SHARED_ROOT,
                ),
                "a shared edge that goes with an end needs that end under the same root, or a \
                 node could hold one without the other. Say `EndpointDeletePolicy::RetainDangling` \
                 for the end, share its type under that root, or make the edge local"
            );
        }
    });
    quote!(#(#ends)*)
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
                #[belongs_to(Group)]
                pub group_id: Option<GroupId>,
                #[belongs_to(Step)]
                pub parent_id: StepId,
                #[belongs_to(Plan)]
                #[ensure_for(Other)]
                pub both: PlanId,
                pub name: String,
            }
        }
    }

    #[test]
    fn a_statement_that_shares_nothing_clear_is_refused() {
        for (args, says) in [
            (quote!(shared), "say where the root is"),
            (quote!(shared()), "say where the root is"),
            (quote!(shared(plan_id)), "say where the root is"),
            (quote!(shared(root, below = plan_id)), "one way to its root"),
            (quote!(shared(root), local), "a type is of one kind"),
            (quote!(transient, local), "a type is of one kind"),
            (quote!(shared(below = name)), "is no relation"),
            (quote!(shared(below = missing)), "is no relation"),
            (quote!(shared(below = group_id)), "can be empty"),
            (quote!(shared(below = parent_id)), "never reaches a root"),
            (quote!(shared(below = both)), "names two parents"),
            (quote!(transient, undoable), "cannot be undoable"),
            (quote!(undoable, transient), "cannot be undoable"),
            (quote!(shared(root)), "is a root of its own"),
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
    fn a_silent_type_registers_no_kind() {
        let said = expanded(quote!(), step());
        assert!(!said.contains("TypeKindRegistration"), "{said}");
        let said = expanded(quote!(shared(below = plan_id), undoable), step());
        assert!(said.contains("TypeKindRegistration"), "{said}");
        assert!(!said.contains("compile_error"), "{said}");
    }
}
