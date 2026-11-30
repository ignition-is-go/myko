//! Work: a list of what is missing, which any node holding a copy may do.
//!
//! An application declares a work type with `#[myko_work(list = View)]`. The
//! view's rows are the pairs of an anchor and an item that lack their result.
//! Saving the result takes the row off every holder's list.

use myko_items::{MykoItem, entry::TypeName};

use crate::view::{ViewItemType, ViewParams};

/// One row of a work list: an item that lacks its result, and the entity its
/// candidates are offered on.
pub trait WorkRow {
    /// Where candidates offer to do the work, such as the album a photo is in.
    type Anchor: MykoItem;
    /// What the work is done for, such as the photo.
    type Item: MykoItem;

    fn anchor(&self) -> &<Self::Anchor as MykoItem>::Id;

    fn item(&self) -> &<Self::Item as MykoItem>::Id;
}

/// A kind of work, declared with `#[myko_work(list = View)]`.
pub trait Work: Send + Sync + 'static {
    type Item: MykoItem;
    /// The view whose rows are what is missing.
    type List: ViewParams<Item: WorkRow<Item = Self::Item>> + Default;

    /// Identity of this work type: the declaring crate and the type name.
    const TYPE: TypeName;
}

/// The row type of a work type's list.
pub type RowOf<W> = <<W as Work>::List as ViewItemType>::Item;

/// The entity type a work type's candidates are offered on.
pub type AnchorOf<W> = <RowOf<W> as WorkRow>::Anchor;
