//! The frames two nodes send each other, and their one byte form.
//!
//! A frame starts with its kind, as every value of the entry format does. A
//! reader that does not know the kind passes the frame over, so a later
//! version can add one.

use myko_entry::{Malformed, PublicKey, Reader, Signature, Writer};

use crate::channel::{Channel, Each};

const HELLO: &str = "myko/peer/hello/1";
const TERMS: &str = "myko/peer/terms/1";
const ASK: &str = "myko/peer/ask/1";
const ANSWER: &str = "myko/peer/answer/1";
const TELL: &str = "myko/peer/tell/1";
const PART: &str = "myko/peer/part/1";
const HEARING: &str = "myko/peer/hearing/1";
const ENOUGH: &str = "myko/peer/enough/1";
const TOOK: &str = "myko/peer/took/1";

/// The bytes an ask or an answer takes besides its kind and its body, at the
/// most. A part of one likewise.
pub const OVERHEAD: usize = 128;

/// What names one connection to both of its ends, and to nobody else.
pub type Binding = [u8; 32];

/// What one end proves its key with. It is the first frame each way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub key: PublicKey,
    /// Drawn at each start of the process.
    pub run: [u8; 16],
    /// The last connection with this peer that the sender knows is gone.
    pub lost: Option<Binding>,
    pub signature: Signature,
}

/// What a node takes from this peer. It can be sent again when it changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Terms {
    /// The longest frame it takes.
    pub frame_bytes: u64,
    /// The longest message it takes in parts.
    pub whole_bytes: u64,
    /// How many bytes of entries it wants in one reply.
    pub reply_bytes: u64,
    /// How many asks of each kind it takes before it answered the first.
    pub asks: u64,
    /// How long it waits for an answer that does not come nearer. The other
    /// end says more often than that what came of it.
    pub answer_ms: u64,
    /// The kinds it answers and hears.
    pub kinds: Vec<String>,
}

/// How an ask was answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Body(Vec<u8>),
    /// The other end does not know the kind.
    UnknownKind,
    /// The answer has this many bytes, which is more than the asker takes.
    TooLong(u64),
    /// The asker sent more of this kind than it may. There is room for one
    /// after this many milliseconds. The asker decides how long it waits.
    Later(u64),
    /// A reply of a run, with more to come that are not asked for: see
    /// [`crate::kind::RUN`]. The next one answers the ask with the hash
    /// `next`. The last answer of a run is one of the others.
    Run {
        reply: Vec<u8>,
        next: [u8; 32],
    },
    /// The end of a run that has more to give. The asker can ask on.
    Over,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Hello(Hello),
    Terms(Terms),
    Ask {
        id: u64,
        kind: String,
        body: Vec<u8>,
    },
    Answer {
        id: u64,
        outcome: Outcome,
    },
    /// Something that wants no answer.
    Tell {
        kind: String,
        body: Vec<u8>,
    },
    /// A part of an ask, an answer or a message that is too long for one
    /// frame. On one channel the parts of one come in order and are over
    /// before those of another begin. Whole frames may come in between.
    Part {
        /// How many bytes are still to come.
        left: u64,
        bytes: Vec<u8>,
    },
    /// How many bytes came of the other end on each channel, those of the
    /// proof and of these frames aside. By it the other end knows that an ask
    /// is still on its way, and that a long message is no longer held here
    /// in parts.
    Hearing(Each<u64>),
    /// The asker wants no more of the run with this number than what is on
    /// its way.
    Enough(u64),
    /// The asker took one more reply of the run with this number, and takes
    /// what follows. The next ones should have so many bytes.
    Took {
        ask: u64,
        space: u64,
    },
    /// A frame of a kind this version does not know.
    Unknown(String),
}

impl Frame {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut writer;
        match self {
            Self::Hello(hello) => {
                writer = Writer::new(HELLO);
                writer.text(&hello.key.to_string()).bytes(&hello.run);
                match &hello.lost {
                    Some(lost) => writer.tag(1).bytes(lost),
                    None => writer.tag(0),
                };
                writer.text(&hello.signature.to_string());
            }
            Self::Terms(terms) => {
                writer = Writer::new(TERMS);
                writer
                    .u64(terms.frame_bytes)
                    .u64(terms.whole_bytes)
                    .u64(terms.reply_bytes)
                    .u64(terms.asks)
                    .u64(terms.answer_ms)
                    .list(&terms.kinds, |writer, kind| {
                        writer.text(kind);
                    });
            }
            Self::Ask { id, kind, body } => {
                writer = Writer::new(ASK);
                writer.u64(*id).text(kind).bytes(body);
            }
            Self::Answer { id, outcome } => {
                writer = Writer::new(ANSWER);
                writer.u64(*id);
                match outcome {
                    Outcome::Body(body) => writer.tag(1).bytes(body),
                    Outcome::UnknownKind => writer.tag(2),
                    Outcome::TooLong(bytes) => writer.tag(3).u64(*bytes),
                    Outcome::Later(millis) => writer.tag(4).u64(*millis),
                    Outcome::Run { reply, next } => writer.tag(5).bytes(next).bytes(reply),
                    Outcome::Over => writer.tag(6),
                };
            }
            Self::Tell { kind, body } => {
                writer = Writer::new(TELL);
                writer.text(kind).bytes(body);
            }
            Self::Part { left, bytes } => {
                writer = Writer::new(PART);
                writer.u64(*left).bytes(bytes);
            }
            Self::Hearing(came) => {
                writer = Writer::new(HEARING);
                for channel in Channel::ALL {
                    writer.u64(*came.of(channel));
                }
            }
            Self::Enough(id) => {
                writer = Writer::new(ENOUGH);
                writer.u64(*id);
            }
            Self::Took { ask, space } => {
                writer = Writer::new(TOOK);
                writer.u64(*ask).u64(*space);
            }
            Self::Unknown(kind) => writer = Writer::new(kind),
        }
        writer.finish()
    }

    /// Reads a frame off a connection.
    ///
    /// # Errors
    ///
    /// Refuses bytes that are not a frame of a known kind in its one form.
    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let (mut frame, size) = Self::read(bytes)?;
        if let Some(body) = frame.body() {
            let from = bytes.len().saturating_sub(size);
            body.extend_from_slice(bytes.get(from..).unwrap_or_default());
        }
        Ok(frame)
    }

    /// The same of bytes that nobody needs any more. A long message is not
    /// held twice this way.
    pub(crate) fn decode_whole(mut bytes: Vec<u8>) -> Result<Self, Malformed> {
        let (mut frame, size) = Self::read(&bytes)?;
        if let Some(body) = frame.body() {
            bytes.drain(..bytes.len().saturating_sub(size));
            *body = bytes;
        }
        Ok(frame)
    }

    /// What the frame ends with, when that can be long.
    const fn body(&mut self) -> Option<&mut Vec<u8>> {
        match self {
            Self::Ask { body, .. }
            | Self::Tell { body, .. }
            | Self::Part { bytes: body, .. }
            | Self::Answer {
                outcome: Outcome::Body(body) | Outcome::Run { reply: body, .. },
                ..
            } => Some(body),
            _ => None,
        }
    }

    /// Reads all but what it ends with, and says how long that is.
    fn read(bytes: &[u8]) -> Result<(Self, usize), Malformed> {
        let mut size = 0;
        let mut last = |bytes: &[u8]| {
            size = bytes.len();
            Vec::new()
        };
        let (kind, mut reader) = Reader::any(bytes)?;
        let frame = match kind {
            HELLO => Self::Hello(Hello {
                key: PublicKey::parse(reader.text("the key")?)?,
                run: fixed(&mut reader, "the run")?,
                lost: match reader.tag("whether a connection was lost")? {
                    0 => None,
                    1 => Some(fixed(&mut reader, "the lost connection")?),
                    tag => return Err(Malformed::UnknownTag { what: "lost", tag }),
                },
                signature: Signature::parse(reader.text("the signature")?)?,
            }),
            TERMS => Self::Terms(Terms {
                frame_bytes: reader.u64("the longest frame")?,
                whole_bytes: reader.u64("the longest message")?,
                reply_bytes: reader.u64("the size of a reply")?,
                asks: reader.u64("the asks")?,
                answer_ms: reader.u64("the wait for an answer")?,
                kinds: reader.list("the kinds", |reader| Ok(reader.text("a kind")?.to_owned()))?,
            }),
            ASK => Self::Ask {
                id: reader.u64("the id")?,
                kind: reader.text("the kind of the ask")?.to_owned(),
                body: last(reader.bytes("the ask")?),
            },
            ANSWER => Self::Answer {
                id: reader.u64("the id")?,
                outcome: match reader.tag("the outcome")? {
                    1 => Outcome::Body(last(reader.bytes("the answer")?)),
                    2 => Outcome::UnknownKind,
                    3 => Outcome::TooLong(reader.u64("the size")?),
                    4 => Outcome::Later(reader.u64("the wait")?),
                    5 => Outcome::Run {
                        next: fixed(&mut reader, "the next ask")?,
                        reply: last(reader.bytes("the reply")?),
                    },
                    6 => Outcome::Over,
                    tag => {
                        return Err(Malformed::UnknownTag {
                            what: "outcome",
                            tag,
                        });
                    }
                },
            },
            TELL => Self::Tell {
                kind: reader.text("the kind of the message")?.to_owned(),
                body: last(reader.bytes("the message")?),
            },
            PART => Self::Part {
                left: reader.u64("what is left")?,
                bytes: last(reader.bytes("the part")?),
            },
            HEARING => {
                let mut came = Each::default();
                for channel in Channel::ALL {
                    *came.of_mut(channel) = reader.u64("what came")?;
                }
                Self::Hearing(came)
            }
            ENOUGH => Self::Enough(reader.u64("the id")?),
            TOOK => Self::Took {
                ask: reader.u64("the id")?,
                space: reader.u64("the size of a reply")?,
            },
            kind => return Ok((Self::Unknown(kind.to_owned()), 0)),
        };
        reader.finish()?;
        Ok((frame, size))
    }
}

/// What the first bytes of a message in parts say of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// The answer to the ask with this number.
    Answer(u64),
    /// Anything else.
    Other,
    /// There are too few of them.
    Unread,
}

impl Start {
    pub(crate) fn of(bytes: &[u8]) -> Self {
        match Reader::any(bytes) {
            Ok((ANSWER, mut reader)) => reader.u64("the id").map_or(Self::Unread, Self::Answer),
            Ok(_) => Self::Other,
            Err(_) => Self::Unread,
        }
    }
}

fn fixed<const N: usize>(
    reader: &mut Reader<'_>,
    what: &'static str,
) -> Result<[u8; N], Malformed> {
    reader
        .bytes(what)?
        .try_into()
        .map_err(|_| Malformed::Truncated(what))
}

/// Which end of a connection a node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Dialer,
    Listener,
}

impl End {
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::Dialer => Self::Listener,
            Self::Listener => Self::Dialer,
        }
    }
}

impl Hello {
    /// The bytes that prove a key on one connection. They name the
    /// connection and the end, so a proof is of no use on another one or
    /// sent back.
    #[must_use]
    pub fn signing_bytes(
        end: End,
        binding: &Binding,
        key: &PublicKey,
        run: &[u8; 16],
        lost: Option<&Binding>,
    ) -> Vec<u8> {
        let mut writer = Writer::new("myko/peer/proof/1");
        writer
            .tag(match end {
                End::Dialer => 1,
                End::Listener => 2,
            })
            .bytes(binding)
            .text(&key.to_string())
            .bytes(run)
            .bytes(lost.map_or(&[], |lost| lost));
        writer.finish()
    }

    /// Whether this is a proof of its key by the end `from` of `binding`.
    #[must_use]
    pub fn is_proof(&self, from: End, binding: &Binding) -> bool {
        let message = Self::signing_bytes(from, binding, &self.key, &self.run, self.lost.as_ref());
        self.key.verify(&message, &self.signature).is_ok()
    }
}

/// A proof of a key that was checked. It can be made on any thread, so the
/// one that owns the node has no work with what strangers send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proved {
    hello: Hello,
    from: End,
    binding: Binding,
    bytes: usize,
}

impl Proved {
    /// Reads the first frame of a connection. `from` is the end that sent
    /// it. `None` when it proves nothing.
    #[must_use]
    pub fn read(frame: &[u8], from: End, binding: &Binding) -> Option<Self> {
        match Frame::decode(frame) {
            Ok(Frame::Hello(hello)) if hello.is_proof(from, binding) => Some(Self {
                hello,
                from,
                binding: *binding,
                bytes: frame.len(),
            }),
            _ => None,
        }
    }

    /// The proof, when it was made by the end `from` of `binding`.
    pub(crate) fn of(self, from: End, binding: &Binding) -> Option<(Hello, usize)> {
        (self.from == from && self.binding == *binding).then_some((self.hello, self.bytes))
    }
}

/// The root names in a piece of news: what changed at the sender.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct News {
    pub root: myko_entry::Root,
    /// The hash of the newest entries the sender holds of each chain. Only a
    /// peer that may read all of the root is told.
    pub front: Option<Front>,
}

/// How far a node is with a root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Front {
    pub hash: [u8; 32],
    /// Whether the node copies all of the root and knows of nothing it lacks.
    pub whole: bool,
}

impl News {
    #[must_use]
    pub fn encode_all(news: &[Self]) -> Vec<u8> {
        let mut writer = Writer::new("myko/news/1");
        writer.list(news, |writer, one| {
            writer.text(&one.root.to_string());
            match &one.front {
                Some(front) => writer
                    .tag(if front.whole { 2 } else { 1 })
                    .bytes(&front.hash),
                None => writer.tag(0),
            };
        });
        writer.finish()
    }

    /// # Errors
    ///
    /// Refuses bytes in any other form.
    pub fn decode_all(bytes: &[u8]) -> Result<Vec<Self>, Malformed> {
        let mut reader = Reader::new(bytes, "myko/news/1")?;
        let news = reader.list("the news", |reader| {
            Ok(Self {
                root: myko_entry::Root::parse(reader.text("the root")?)?,
                front: match reader.tag("how far the sender is")? {
                    0 => None,
                    tag @ (1 | 2) => Some(Front {
                        hash: fixed(reader, "the front")?,
                        whole: tag == 2,
                    }),
                    tag => return Err(Malformed::UnknownTag { what: "front", tag }),
                },
            })
        })?;
        reader.finish()?;
        Ok(news)
    }
}
