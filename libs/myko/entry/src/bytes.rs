//! The one byte form of every signed value.
//!
//! A value is a kind text followed by its fields in a fixed order. Text and
//! byte fields carry their length, numbers are big-endian at a stated width,
//! and a list carries its count. Nothing is optional by omission, so a value
//! has exactly one encoding and a reader refuses any other.

use std::fmt::Write as _;

/// Why bytes were not read as the value they claim to be.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Malformed {
    #[error("the bytes end before {0}")]
    Truncated(&'static str),
    #[error("{0} bytes follow the last field")]
    Trailing(usize),
    #[error("{0} is not UTF-8")]
    NotUtf8(&'static str),
    #[error("expected kind {expected}, found {found}")]
    WrongKind {
        expected: &'static str,
        found: String,
    },
    #[error("unknown {what} tag {tag}")]
    UnknownTag { what: &'static str, tag: u8 },
    #[error("unknown algorithm in {0}")]
    UnknownAlgorithm(String),
    #[error("unknown entry format {0}")]
    UnknownFormat(u32),
    #[error("{0}")]
    Invalid(&'static str),
}

impl Malformed {
    /// What this build does not know in bytes that a later one may read: a
    /// tag, or an algorithm. `None` for bytes that no build reads.
    ///
    /// A published kind takes a new form in one of three ways: a new kind text,
    /// a new tag, or a new algorithm. The bytes of the forms that exist never
    /// change. So bytes that end early, that go on past the last field, that
    /// are out of order, or that hold a value out of bounds are garbage to
    /// every build.
    #[must_use]
    pub fn unknown_form(&self) -> Option<String> {
        match self {
            Self::UnknownTag { what, tag } => Some(format!("{what} tag {tag}")),
            Self::UnknownAlgorithm(text) => {
                let (algorithm, value) = text.split_once(':')?;
                let is_name = !algorithm.is_empty()
                    && algorithm
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
                let is_value = !value.is_empty()
                    && value
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
                // NOTE(ts): an id of another kind, and a known algorithm with
                // a value that is not its own, are no later form.
                (is_name && is_value && !KNOWN_ALGORITHMS.contains(&algorithm))
                    .then(|| format!("algorithm {algorithm}"))
            }
            Self::Truncated(_)
            | Self::Trailing(_)
            | Self::NotUtf8(_)
            | Self::WrongKind { .. }
            | Self::UnknownFormat(_)
            | Self::Invalid(_) => None,
        }
    }
}

const KNOWN_ALGORITHMS: [&str; 2] = ["blake3", "ed25519"];

// NOTE(ts): `usize` is at most 64 bits on every target Rust supports, so the
// fallback is never taken. `as` is denied in this workspace.
fn length(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

/// Writes a value in its one byte form.
pub struct Writer(Vec<u8>);

impl Writer {
    #[must_use]
    pub fn new(kind: &str) -> Self {
        let mut writer = Self(Vec::new());
        writer.text(kind);
        writer
    }

    pub fn text(&mut self, text: &str) -> &mut Self {
        self.bytes(text.as_bytes())
    }

    pub fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.u64(length(bytes.len()));
        self.0.extend_from_slice(bytes);
        self
    }

    pub fn tag(&mut self, tag: u8) -> &mut Self {
        self.0.push(tag);
        self
    }

    pub fn u32(&mut self, value: u32) -> &mut Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    pub fn u64(&mut self, value: u64) -> &mut Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    pub fn list<T>(&mut self, items: &[T], mut each: impl FnMut(&mut Self, &T)) -> &mut Self {
        self.u64(length(items.len()));
        for item in items {
            each(self, item);
        }
        self
    }

    pub(crate) const fn len(&self) -> usize {
        self.0.len()
    }

    /// Goes back to the first `len` bytes, so that texts which start alike
    /// are written in one buffer, one after another.
    pub fn truncate(&mut self, len: usize) -> &mut Self {
        self.0.truncate(len);
        self
    }

    pub(crate) fn written(&self) -> &[u8] {
        &self.0
    }

    #[must_use]
    pub fn finish(self) -> Vec<u8> {
        self.0
    }
}

/// Reads a value field by field, in the order it was written.
#[derive(Debug, Clone, Copy)]
pub struct Reader<'a> {
    rest: &'a [u8],
}

// NOTE(ts): every one of these fails for one reason, that the bytes are not
// what the caller asked for, and `Malformed` says which.
#[allow(clippy::missing_errors_doc)]
impl<'a> Reader<'a> {
    /// Opens a value of one known kind.
    ///
    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn new(bytes: &'a [u8], kind: &'static str) -> Result<Self, Malformed> {
        let (found, reader) = Self::any(bytes)?;
        if found == kind {
            Ok(reader)
        } else {
            Err(Malformed::WrongKind {
                expected: kind,
                found: found.to_owned(),
            })
        }
    }

    /// Opens a value and says which kind it claims to be.
    ///
    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn any(bytes: &'a [u8]) -> Result<(&'a str, Self), Malformed> {
        let mut reader = Self { rest: bytes };
        let kind = reader.text("the kind")?;
        Ok((kind, reader))
    }

    /// Reads on after the first `gone` bytes of a value.
    pub(crate) fn past(bytes: &'a [u8], gone: usize) -> Self {
        Self {
            rest: bytes.get(gone..).unwrap_or_default(),
        }
    }

    /// What was not read yet.
    pub(crate) const fn rest(&self) -> &'a [u8] {
        self.rest
    }

    fn take(&mut self, len: usize, what: &'static str) -> Result<&'a [u8], Malformed> {
        let (taken, rest) = self
            .rest
            .split_at_checked(len)
            .ok_or(Malformed::Truncated(what))?;
        self.rest = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self, what: &'static str) -> Result<[u8; N], Malformed> {
        self.take(N, what)?
            .try_into()
            .map_err(|_| Malformed::Truncated(what))
    }

    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn text(&mut self, what: &'static str) -> Result<&'a str, Malformed> {
        std::str::from_utf8(self.bytes(what)?).map_err(|_| Malformed::NotUtf8(what))
    }

    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn bytes(&mut self, what: &'static str) -> Result<&'a [u8], Malformed> {
        let len = usize::try_from(self.u64(what)?).map_err(|_| Malformed::Truncated(what))?;
        self.take(len, what)
    }

    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn tag(&mut self, what: &'static str) -> Result<u8, Malformed> {
        Ok(u8::from_be_bytes(self.array(what)?))
    }

    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn u32(&mut self, what: &'static str) -> Result<u32, Malformed> {
        Ok(u32::from_be_bytes(self.array(what)?))
    }

    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn u64(&mut self, what: &'static str) -> Result<u64, Malformed> {
        Ok(u64::from_be_bytes(self.array(what)?))
    }

    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn list<T>(
        &mut self,
        what: &'static str,
        mut each: impl FnMut(&mut Self) -> Result<T, Malformed>,
    ) -> Result<Vec<T>, Malformed> {
        let count = self.u64(what)?;
        let mut items = Vec::new();
        for _ in 0..count {
            items.push(each(self)?);
        }
        Ok(items)
    }

    /// Goes past a list whose items `read` reads. They are read again as they
    /// are gone through, so however many there are they take no memory.
    ///
    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn listed<T>(
        &mut self,
        what: &'static str,
        read: fn(&mut Self) -> Result<T, Malformed>,
    ) -> Result<Listed<'a, T>, Malformed> {
        let count = self.u64(what)?;
        let from = *self;
        for _ in 0..count {
            read(self)?;
        }
        Ok(Listed { count, from, read })
    }

    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub const fn finish(self) -> Result<(), Malformed> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(Malformed::Trailing(self.rest.len()))
        }
    }
}

/// A list in a value that was found to be in its one form.
pub struct Listed<'a, T> {
    count: u64,
    from: Reader<'a>,
    read: fn(&mut Reader<'a>) -> Result<T, Malformed>,
}

impl<T> Listed<'_, T> {
    /// How many items are left.
    #[must_use]
    pub const fn count_left(&self) -> u64 {
        self.count
    }
}

impl<T> Clone for Listed<'_, T> {
    fn clone(&self) -> Self {
        Self { ..*self }
    }
}

impl<T> std::fmt::Debug for Listed<'_, T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} items", self.count)
    }
}

impl<T> Iterator for Listed<'_, T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.count = self.count.checked_sub(1)?;
        (self.read)(&mut self.from).ok()
    }
}

/// Refuses a list that is not in its one order, so a set has one encoding.
pub fn strictly_ascending<T, K: Ord>(
    items: &[T],
    key: impl Fn(&T) -> K,
    what: &'static str,
) -> Result<(), Malformed> {
    if items
        .windows(2)
        .all(|pair| matches!(pair, [left, right] if key(left) < key(right)))
    {
        Ok(())
    } else {
        Err(Malformed::Invalid(what))
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _infallible = write!(text, "{byte:02x}");
        text
    })
}

/// Reads lowercase hexadecimal only, because an id is compared byte for byte.
pub fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    const fn nibble(digit: u8) -> Option<u8> {
        match digit {
            b'0'..=b'9' => digit.checked_sub(b'0'),
            b'a'..=b'f' => match digit.checked_sub(b'a') {
                Some(value) => value.checked_add(10),
                None => None,
            },
            _ => None,
        }
    }
    let (pairs, []) = text.as_bytes().as_chunks::<2>() else {
        return None;
    };
    if pairs.len() != N {
        return None;
    }
    let mut out = [0_u8; N];
    for (byte, [high, low]) in out.iter_mut().zip(pairs) {
        *byte = nibble(*high)?.checked_mul(16)?.checked_add(nibble(*low)?)?;
    }
    Some(out)
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn a_value_reads_back_field_by_field() -> Result<(), Malformed> {
        let mut writer = Writer::new("test/1");
        writer.text("name").u32(7).u64(9).tag(2).bytes(&[1, 2, 3]);
        writer.list(&[4_u64, 5], |writer, item| {
            writer.u64(*item);
        });
        let bytes = writer.finish();

        let mut reader = Reader::new(&bytes, "test/1")?;
        assert_eq!(reader.text("name")?, "name");
        assert_eq!(reader.u32("a")?, 7);
        assert_eq!(reader.u64("b")?, 9);
        assert_eq!(reader.tag("c")?, 2);
        assert_eq!(reader.bytes("d")?, [1, 2, 3]);
        assert_eq!(reader.list("e", |reader| reader.u64("item"))?, [4, 5]);
        reader.finish()
    }

    #[test]
    fn a_reader_refuses_another_kind_a_short_value_and_a_long_one() {
        let mut writer = Writer::new("test/1");
        writer.u32(7);
        let bytes = writer.finish();
        assert!(matches!(
            Reader::new(&bytes, "test/2"),
            Err(Malformed::WrongKind { .. })
        ));

        let short = bytes.split_last().map(|(_, rest)| rest).unwrap_or_default();
        let read = Reader::new(short, "test/1").and_then(|mut reader| reader.u32("a"));
        assert_eq!(read, Err(Malformed::Truncated("a")));

        let unread = Reader::new(&bytes, "test/1").and_then(Reader::finish);
        assert_eq!(unread, Err(Malformed::Trailing(4)));
    }

    #[test]
    fn hexadecimal_is_lowercase_and_exact_length() {
        assert_eq!(hex(&[0, 171, 255]), "00abff");
        assert_eq!(unhex::<3>("00abff"), Some([0, 171, 255]));
        assert_eq!(unhex::<3>("00ABFF"), None);
        assert_eq!(unhex::<3>("00abf"), None);
        assert_eq!(unhex::<3>("00abff00"), None);
    }
}
