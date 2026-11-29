//! Items that use `ensure_for` and `#[searchable]` without the myko prelude or a `uuid` dependency.
//!
//! This crate compiling is the regression test: the generated `ensure_for` code once
//! named `uuid::Uuid` directly, and the generated search report once called a trait
//! method that only resolved with the prelude imported.

use myko::myko_item;

/// The item the ensured item is created for.
#[myko_item]
pub struct Parent {
    #[searchable]
    pub name: String,
}

/// Created by the framework for every `Parent`.
#[myko_item]
pub struct Shadow {
    #[ensure_for(Parent)]
    pub parent_id: ParentId,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_search_report_is_usable() {
        let report = SearchParent {
            query: "a".into(),
            limit: 1,
        };
        assert_eq!(report.limit, 1);
    }
}
