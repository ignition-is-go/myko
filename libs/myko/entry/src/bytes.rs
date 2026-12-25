//! The one byte form of every signed value.
//!
//! A value is a kind text followed by its fields in a fixed order. Text and
//! byte fields carry their length, numbers are big-endian at a stated width,
//! and a list carries its count. Nothing is optional by omission, so a value
//! has exactly one encoding and a reader refuses any other.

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

pub struct Writer(Vec<u8>);

impl Writer {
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

    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Goes back to the first `len` bytes, so that texts which start alike
    /// are written in one buffer, one after another.
    pub fn truncate(&mut self, len: usize) -> &mut Self {
        self.0.truncate(len);
        self
    }

    pub fn written(&self) -> &[u8] {
        &self.0
    }

    pub fn finish(self) -> Vec<u8> {
        self.0
    }
}

pub struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    /// Opens a value of one known kind.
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
    pub fn any(bytes: &'a [u8]) -> Result<(&'a str, Self), Malformed> {
        let mut reader = Self { rest: bytes };
        let kind = reader.text("the kind")?;
        Ok((kind, reader))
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

    pub fn text(&mut self, what: &'static str) -> Result<&'a str, Malformed> {
        std::str::from_utf8(self.bytes(what)?).map_err(|_| Malformed::NotUtf8(what))
    }

    pub fn bytes(&mut self, what: &'static str) -> Result<&'a [u8], Malformed> {
        let len = usize::try_from(self.u64(what)?).map_err(|_| Malformed::Truncated(what))?;
        self.take(len, what)
    }

    pub fn tag(&mut self, what: &'static str) -> Result<u8, Malformed> {
        Ok(u8::from_be_bytes(self.array(what)?))
    }

    pub fn u32(&mut self, what: &'static str) -> Result<u32, Malformed> {
        Ok(u32::from_be_bytes(self.array(what)?))
    }

    pub fn u64(&mut self, what: &'static str) -> Result<u64, Malformed> {
        Ok(u64::from_be_bytes(self.array(what)?))
    }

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

    pub const fn finish(self) -> Result<(), Malformed> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(Malformed::Trailing(self.rest.len()))
        }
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

/// Writes a value that may be absent, after a tag that says so.
pub fn write_option<T>(
    writer: &mut Writer,
    value: Option<&T>,
    write: impl FnOnce(&T, &mut Writer),
) {
    match value {
        Some(value) => write(value, writer.tag(1)),
        None => {
            writer.tag(0);
        }
    }
}

pub fn read_option<'a, T>(
    reader: &mut Reader<'a>,
    what: &'static str,
    read: impl FnOnce(&mut Reader<'a>) -> Result<T, Malformed>,
) -> Result<Option<T>, Malformed> {
    match reader.tag(what)? {
        0 => Ok(None),
        1 => read(reader).map(Some),
        tag => Err(Malformed::UnknownTag { what, tag }),
    }
}

pub fn hex(bytes: &[u8]) -> String {
    const fn digit(nibble: u8) -> char {
        match nibble {
            0..=9 => b'0'.wrapping_add(nibble) as char,
            _ => b'a'.wrapping_add(nibble.wrapping_sub(10)) as char,
        }
    }
    // NOTE(ts): most of what is signed or hashed names something by its hash,
    // so this runs often. The formatter takes many times as long.
    let mut text = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        text.push(digit(byte >> 4));
        text.push(digit(byte & 0xf));
    }
    text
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
