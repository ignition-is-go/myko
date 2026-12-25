# Changing stored types

A row stays in the journal for years. A crate that defines stored types keeps a file, `stored-types.txt`, that says how each type was stored at each major. A store uses it to read old rows. When it cannot read some, it keeps them and says so.

In this guide, *write the file* means this command, in the folder of the crate:

```sh
MYKO_STORED_TYPES=write cargo test --test stored_types
```

Nobody edits the file by hand, with the one exception below. Its majors are not the versions of the crate. One is added only when a stored type changes.

## First adoption

1. Make an empty `stored-types.txt` beside `Cargo.toml`.
2. Call `myko::stored_types!();` at the root of the crate.
3. Add `tests/stored_types.rs` with `myko::check_stored_types!(the_crate);`.
4. Write the file and commit it. The test asks for `#[derive(myko::Stored)]` or `#[stored_as(...)]` where it cannot know a type.
5. Add the release step below.

Before the file existed, a build stored rows at the major of the crate's version. When a store is in use already, and the last build on it had another major than the version you have now, put the line `first major 7` with that one in the empty file before step 4. That is right only if no stored type changed since. If one did, add the file to that older version first.

## The release step

A release closes the newest major. Nothing can be added to a closed one. Run this after the version is stamped and before the commit and the tag:

```yaml
- run: cargo flux stamp "$VERSION" && cargo update --workspace
- run: MYKO_STORED_TYPES=release cargo test --workspace --test stored_types
```

It fails when the file is out of date, and when a changed type would go out in a release that is not a breaking one.

## A release without a change

Do nothing. The file stays as it is, and builds of both releases use one store in turn.

## A release with a change

1. Change the type, and write the file. The test then names each reader that is missing.
2. Name it, as in `#[myko_item(reads(2 = with_unit))]`. It gets a field name and the old value. `myko::stored::as_is` is for values that are read as they are. A new field needs a default or an `Option`.
3. Commit with `!` in the header, since an older build cannot read the new rows.

Keep every reader for good. A field with another name keeps the old one as a serde alias. When only the meaning of a value changes, such as its unit, say it with `#[stored_as("meters", sample = 1.5)]`, or nothing will notice.

If the test says that a released major was changed, a release was made while your branch was open. Take the file from the main branch and write it again.

## A rename, a move, a removal

- **Rename.** Say `#[myko_item(was("OldName"))]` on the type. An undo does not reach back over it. The transaction is no longer in the list, and whoever asks for it by its id is told the new name.
- **Move to another crate.** The old crate says `myko::stored_types!(gone("Note"))`, and its file is written. The new one says `was("old-crate/Note", until = 5, reads(1..=3 = first, 4 = second))`, where 5 is the old crate's major without the type. Every major before it needs a reader.
- **Removal.** Say `gone("Note")`. The rows stay in the journal and no server gets them.

When only some builds have a type, as with a feature, say `myko::stored_types!(optional("Note"))`, and write the file in a build that has it.

A name is never given to another type. The same type can have its name again, with `was`.

## What an operator sees

The store starts and serves what it can read. Its health is not good for as long as it holds something, and names the type, the major and the number of rows. The log has the same at the start.

- **"holds rows back and refuses writes"**: a whole crate waits, because a reader is missing or a newer build raised the store. Start a build that has the reader, or the newer build. Nothing is lost.
- **"rows do not decode as their type"**: single rows have a value that nothing reads. The others are served. A build that reads them serves them again.
- **"no release has the newest major"**, in the log only: this is a development build on a store. Do not keep such a store.

A store that a newer build raised cannot go back to the older build. Copy the folder before the first start.
