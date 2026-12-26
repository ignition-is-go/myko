# Changing stored types

A row stays in a store for years. When a type changes, the rows that are stored already do not. This guide says what to do so that the new build reads them.

Each crate with stored types has a file, `stored-types.txt`. It records the shape of every type, and gets a new section when one changes. The sections are numbered. The number is called a *major*. It is not the version of the crate.

You never edit the file. After each change of a type, run this in the folder of the crate:

```sh
MYKO_STORED_TYPES=write cargo test --test stored_types
```

It records the change, and then says what is still missing. Below, this is called *write the file*. Commit the file with the change.

## What `reads(N)` names

`N` is the major that **recorded the old shape**. It is the number after `at` in the file, above the last section that has the type. It is not the major that you are making.

```text
at 2                  <- the change you make now
not released
stored Note
  rank: string

at 1                  <- the shape of the rows that are stored
released in 4.2.0, ...
stored Note
  rank: i64
```

`Note` changed at 2, and the old rows have the shape of 1. So the type says how to read 1:

```rust
#[myko_item(reads(1 = rank_as_text))]
pub struct Note {
    pub rank: String,
}

/// Gets each field of an old row, and gives the value that the next shape has.
fn rank_as_text(field: &str, value: Value) -> Option<Value> {
    match field {
        "rank" => Some(value.as_i64()?.to_string().into()),
        _ => Some(value),
    }
}
```

You need not work the number out. When you write the file without the reader, the test says which one is missing, as in `reads(1 = ...)`.

A reader gives the shape of the **next** section, not that of today. When `Note` changes again at 3, keep this reader and add one: `reads(1 = rank_as_text, 2 = second)`. Never take a reader away.

`None` says that this is no value the old shape can have. The store then holds the rows of the crate and says so.

The test makes rows of every old shape, gives them to the readers, and reads the result as the type. A reader that gives the wrong type of value fails there.

## The five everyday changes

### 1. Add a field

Give it a default, or make it an `Option`. The old values stay as they are, and `as_is` says that.

```rust
#[myko_item(reads(1 = myko::stored::as_is))]
pub struct Note {
    pub text: String,
    #[serde(default)]
    pub pinned: bool,       // new
}
```

Commit with `!`, as in `feat!: pin a note`. A build of the release before this one cannot read the new rows.

### 2. Change the type of a field

Write a reader, as above. Commit with `!`.

### 3. Rename a field

Keep the old name as an alias, for good. Commit with `!`.

```rust
#[myko_item(reads(1 = myko::stored::as_is))]
pub struct Note {
    #[serde(alias = "text")]
    pub body: String,       // was `text`
}
```

### 4. Rename a type

Say what it was. Commit with `!`. An undo does not reach back over the rename.

```rust
#[myko_item(was("Note"), reads(1 = myko::stored::as_is))]
pub struct Page { /* ... */ }
```

`reads(1 = ...)` is needed only when the shape changed too.

### 5. Add a type, or remove one

**A new type** needs nothing but the file. It can go out in a minor release, so no `!`. A build that does not have the type leaves its rows as they are and says so in its health.

**A type that you remove** has to be named, since its rows are still stored. Commit with `!`.

```rust
myko::stored_types!(gone("Note"));
```

## Less common changes

- **Move a type to another crate.** The old crate says `gone("Note")`, and its file is written. The new one says `was("old-crate/Note", until = 5, reads(1..=3 = first, 4 = second))`. Here 5 is the major at which the file of the old crate says `gone Note`. Every major before it needs a reader. The test of the new crate looks the name up in the old crate. If the new crate does not use the old one, add it to the `dev-dependencies` and name it in the test, as in `myko::check_stored_types!(new_crate, old_crate);`. Use the version that says `gone Note`.
- **A value gets another meaning**, such as another unit, and its type stays. Nothing can notice that. Say it with `#[stored_as("meters", sample = 1.5)]`, and it is a change like any other.
- **Only some builds have a type**, as with a feature. Say `myko::stored_types!(optional("Note"))`, and write the file in a build that has it.
- **A name is never given to another type.** The same type can have its name again, with `was`.

**If the test says that a released major was changed**, a release was made while your branch was open. Take the file from the main branch and write it again.

## First adoption

1. Make an empty `stored-types.txt` beside `Cargo.toml`.
2. Call `myko::stored_types!();` at the root of the crate.
3. Add `tests/stored_types.rs` with `myko::check_stored_types!(the_crate);`.
4. Write the file and commit it. The test asks for `#[derive(myko::Stored)]` or `#[stored_as(...)]` where it cannot know a type.
5. Add the lines below to your release.

Before the file existed, a build stored rows at the major of the crate's version. When a store is in use already, and the last build on it had another major than the version you have now, put the line `first major 7` with that one in the empty file before step 4. That is right only if no stored type changed since. If one did, add the file to that older version first.

## The release

There is one rule. **Every release is compared with the release before it, before its tag exists.** This is one command. It takes the version that the release will have:

```sh
MYKO_STORED_TYPES=release MYKO_STORED_TYPES_VERSION="$VERSION" \
  cargo test --workspace --test stored_types
```

It looks at the source only, so it can stand before the build or after it. A program that was built before the command ran is as good as one that was built after it. Run it before the build when you can. It fails sooner there.

It prints the tag that it compared with, and why that one. It fails, and leaves the files as they were, when

- a type that is released changed, and the file does not have it as a new major,
- a change would go out in a release that is not a breaking one,
- a reader is missing or gives the wrong type of value,
- the last release has no crate of this name, but has a file of a crate that is gone and has types of the same names. For a crate with a new name, say so in its types, as in `was("old-name/Note", ...)`,
- it is not clear which release was the last one.

Otherwise it closes what is open in the file, for this release. Commit the file with the stamp.

**Which release is the last one.** Tags such as `v1.2.3` and `notes-v1.2.3` count, for a crate `notes`. The last release is the newest that this commit comes after, or the highest version below the new one when there is none. When these are two that say different things of the crate, the command stops and names both. Then name the right one, as in `MYKO_STORED_TYPES_LAST=v1.2.3`. For the very first release, say `MYKO_STORED_TYPES_LAST=none`. That is refused as soon as there is a release, so take it out after the first.

**What it needs in a workflow:** the whole history with its tags (`fetch-depth: 0`), and everything that `cargo test` needs, such as the access to private dependencies.

### Stamp and tag on the default branch

```sh
VERSION=$(cargo flux version)
MYKO_STORED_TYPES=release MYKO_STORED_TYPES_VERSION="$VERSION" \
  cargo test --workspace --test stored_types           # new
cargo flux stamp "$VERSION"
git add Cargo.toml Cargo.lock 'crates/*/Cargo.toml' 'crates/*/stored-types.txt'   # the last one is new
git commit -m "chore(release): v$VERSION"
git tag "v$VERSION"
git push --atomic origin HEAD:main "v$VERSION"
```

A script that refuses other changes than those of the stamp has to let `stored-types.txt` pass.

### Stamp on a commit that is on no branch

The same command, before the commit. Nothing has to come back to the branch. There the file goes on saying `not released`, and the next change gets a major of its own all the same, because it is compared with the tag.

```sh
VERSION=$(cargo flux version)
MYKO_STORED_TYPES=release MYKO_STORED_TYPES_VERSION="$VERSION" \
  cargo test --workspace --test stored_types           # new
git switch --detach
cargo flux stamp "$VERSION"
git add -u
git commit -m "chore(release): v$VERSION"
git tag "v$VERSION"
git push origin "v$VERSION"
```

### Canaries beside releases

Run the same command for a canary, with its version, such as `5.0.0-canary.3`. A canary is any version with a `-`. It is compared with the last release too, and it closes nothing. So its types can still change before the release, under the same major. The next part says what a store does then.

## A machine with older data

You change a type, start your build on a folder that has rows, change the type again and start again. Both times the major is the same, because no release came between. Only the form is another one.

A store notes in which form it first wrote each type at each major. When a build brings another form of the same major, the store looks at the rows of that type. It serves each row that the build reads **exactly**: nothing that is stored would be lost or changed if the build wrote the row back. It keeps the others as they are, refuses to write over them, and names them in its health with both forms. All other types go on as before.

So you can do one of these:

- **Go back** to the form that the rows have. They are there again.
- **Leave it.** The build works without those rows.
- **Throw the folder away**, when the data is only for a test.

A store that only releases have opened never gets there, since a released major has one form.

This has four limits:

- A value got another meaning under the same type, and nobody said it with `#[stored_as(...)]`.
- Another node wrote a row in another form. Its rows come without a note, so a row is kept only when it has a value that this build does not have a field for.
- The store is older than these notes. Its rows are taken to have the form of the first build that takes notes. The log names what such a row loses, once.
- A raise to a new major by a test build cannot be taken back. A later form of that major starts from the values that the test build made.

## What an operator sees

The store starts and serves what it can read. Its health is not good for as long as it leaves something out, and names the type, the major and the number of rows. The log has the same at the start, with some ids. Nothing is lost in any of these cases.

- **"holds rows back and refuses writes"**: a crate or a type waits. The text says why. A reader is missing, or a newer build raised the store. Start a build that has the reader, or the newer build.
- **"keeps rows that this build does not read exactly"**: the text gives the reason for each type. With "stored with ..., read with ...", a build that is no release wrote them, in the first form of the two. Start that build again to have them back, or go on without them. With "another node wrote it", a node with another build sent a value that this build has no field for. Start the same build on both.
- **"a newer build wrote rows of types that this one does not have"**: they stay as they are, and the newer build has them again. An undo that would touch one is refused here.
- **"rows do not decode as their type"**: single rows have a value that nothing reads. The others are served. A build that reads them serves them again.

A store that a newer build raised cannot go back to the older build. Copy the folder before the first start.
