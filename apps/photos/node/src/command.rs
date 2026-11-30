//! The one command set. Headless lines and TUI keys both become a [`Command`] and run through
//! [`crate::app::App::run`], so the terminal and scripts exercise the same operations.

use std::path::PathBuf;

use myko_node::NativeNodeDescriptor;
use myko_photos_core::{AlbumId, Device, Favorite, PhotoId};
use myko_photos_harness::PermissionRole;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    NewAlbum {
        title: String,
    },
    UseAlbum(AlbumId),
    Add(PhotoSource),
    Caption {
        photo: PhotoId,
        text: String,
    },
    Favorite {
        photo: PhotoId,
        favorite: Favorite,
    },
    /// Remembers a place that may hold albums.
    Link(PeerName),
    Unlink(PeerName),
    /// Keeps a copy of an album from every linked place.
    Watch(AlbumId),
    Unwatch(AlbumId),
    /// Lets another principal watch (or change) an album, and tells its nodes so. The peer is
    /// a linked node of that principal, or the principal's name.
    Share {
        album: AlbumId,
        peer: PeerName,
        role: PermissionRole,
    },
    Unshare {
        album: AlbumId,
        peer: PeerName,
    },
    /// Starts a principal on this node, which then acts for it.
    MeNew {
        name: String,
    },
    /// Asks to be vouched for by a node that already acts for a principal, linking it first
    /// when one is named.
    MeJoin(Option<PeerName>),
    /// Links a node this one may ask to vouch for it, and shows whom it acts for, without asking.
    MePick(PeerName),
    /// Forgets the picked node.
    MeUnpick,
    /// Says no to a node that vouched for this one, until it vouches again.
    MeDecline(PeerName),
    /// Says a linked node is another node of the principal this node acts for.
    Vouch(PeerName),
    /// Removes a node from the principal this node acts for.
    Unvouch(PeerName),
    /// Prints the principal this node acts for and that principal's nodes.
    Who,
    /// Prints this node's address as one line for another node's `link`.
    Whoami,
    /// Lists nodes seen through LAN discovery, numbered for `link <n>`.
    Nearby,
    Ls,
    /// Lists the albums other principals have shared with this node's principal.
    Offered,
    Peers,
    Wait {
        what: Count,
        at_least: usize,
    },
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhotoSource {
    Path(PathBuf),
    /// The first file in the photos folder that the current album does not hold yet.
    NextFromFolder,
    /// Bytes handed over by an embedding app; `name` stands in for the file name the caption comes from.
    Bytes {
        name: String,
        bytes: Vec<u8>,
    },
}

/// A peer as a person names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerName {
    /// A device with a `.peer` file in the mesh dir.
    Device(Device),
    /// A pasted `whoami` line.
    Address(NativeNodeDescriptor),
    /// Entry `n` (from 1) of `nearby`.
    Nearby(usize),
    /// The short endpoint id `peers` shows.
    Endpoint(String),
}

/// Most digits a `nearby` number has; anything longer is a short endpoint id.
const NEARBY_DIGITS: usize = 3;

impl std::fmt::Display for PeerName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Device(device) => device.fmt(formatter),
            Self::Address(descriptor) => descriptor.endpoint.id.fmt_short().fmt(formatter),
            Self::Nearby(n) => write!(formatter, "nearby {n}"),
            Self::Endpoint(short) => formatter.write_str(short),
        }
    }
}

impl std::str::FromStr for PeerName {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err(
                "missing peer: a device, a myko1: address, a nearby number or an id from `peers`"
                    .to_owned(),
            );
        }
        if text.starts_with("myko1:") {
            return myko_photos_harness::parse_address(text).map(Self::Address);
        }
        if let Ok(device) = text.parse() {
            return Ok(Self::Device(device));
        }
        if text.len() <= NEARBY_DIGITS
            && let Ok(n) = text.parse::<usize>()
        {
            return (n > 0)
                .then_some(Self::Nearby(n))
                .ok_or_else(|| "nearby numbers start at 1".to_owned());
        }
        Ok(Self::Endpoint(text.to_owned()))
    }
}

/// What `wait` counts on this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Count {
    Albums,
    Photos,
    /// Photos whose original chunks are all on this node.
    Complete,
    Thumbs,
    /// Albums other principals shared with this node's principal.
    Offered,
    /// Nodes of the principal this node acts for, this one included.
    Nodes,
}

pub const HELP: &str = "commands: me new <name> | me join [<peer>] | me pick [<peer>] | me decline <peer> | vouch <peer> | unvouch <peer> | who | \
                        album new <title> | album use <id> | add <path>|next | caption <photo-id> <text> | \
                        favorite <photo-id> on|off | link <device|address|n> | unlink <peer> | watch <album-id> | \
                        unwatch <album-id> | share <album-id> <peer|principal> watch|change | \
                        unshare <album-id> <peer|principal> | whoami | nearby | ls | offered | peers | \
                        wait albums|photos|complete|thumbs|offered|nodes <n> | quit";

fn parse_role(word: Option<&str>) -> Result<PermissionRole, String> {
    match word {
        Some("watch") => Ok(PermissionRole::Viewer),
        Some("change") => Ok(PermissionRole::Full),
        _ => Err("usage: share <album-id> <peer|principal> watch|change".to_owned()),
    }
}

impl Command {
    fn parse_me(rest: &str) -> Result<Self, String> {
        Ok(match rest.split_once(' ').unwrap_or((rest, "")) {
            ("new", name) if !name.trim().is_empty() => Self::MeNew {
                name: name.trim().to_owned(),
            },
            ("join", "") => Self::MeJoin(None),
            ("join", peer) => Self::MeJoin(Some(peer.parse()?)),
            ("pick", "") => Self::MeUnpick,
            ("pick", peer) => Self::MePick(peer.parse()?),
            ("decline", peer) if !peer.trim().is_empty() => Self::MeDecline(peer.parse()?),
            _ => {
                return Err(
                        "usage: me new <name> | me join [<peer>] | me pick [<peer>] | me decline <peer>"
                            .to_owned(),
                    );
            }
        })
    }

    /// Parses one headless line.
    ///
    /// # Errors
    ///
    /// Returns a usage message for anything that is not a command.
    pub fn parse(line: &str) -> Result<Self, String> {
        let line = line.trim();
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        let rest = rest.trim();
        let mut args = rest.split_whitespace();
        let command = match word {
            "album" => match rest.split_once(' ').unwrap_or((rest, "")) {
                ("new", title) if !title.trim().is_empty() => Self::NewAlbum {
                    title: title.trim().to_owned(),
                },
                ("use", id) if !id.trim().is_empty() => Self::UseAlbum(AlbumId::from(id.trim())),
                _ => return Err("usage: album new <title> | album use <id>".to_owned()),
            },
            "add" => match rest {
                "" => return Err("usage: add <path> | add next".to_owned()),
                "next" => Self::Add(PhotoSource::NextFromFolder),
                path => Self::Add(PhotoSource::Path(PathBuf::from(path))),
            },
            "caption" => match rest.split_once(' ') {
                Some((photo, text)) => Self::Caption {
                    photo: PhotoId::from(photo),
                    text: text.trim().to_owned(),
                },
                None => return Err("usage: caption <photo-id> <text>".to_owned()),
            },
            "favorite" => {
                let usage = "usage: favorite <photo-id> on|off";
                let photo = PhotoId::from(args.next().ok_or(usage)?);
                let favorite = match args.next() {
                    Some("on") => Favorite::Marked,
                    Some("off") => Favorite::NotMarked,
                    _ => return Err(usage.to_owned()),
                };
                Self::Favorite { photo, favorite }
            }
            // NOTE(ts): an address is one token, but a paste may wrap it, so `link` takes the whole rest.
            "link" => Self::Link(rest.parse()?),
            "unlink" => Self::Unlink(rest.parse()?),
            "watch" => Self::Watch(AlbumId::from(args.next().ok_or("usage: watch <album-id>")?)),
            "unwatch" => Self::Unwatch(AlbumId::from(
                args.next().ok_or("usage: unwatch <album-id>")?,
            )),
            "share" => {
                let usage = "usage: share <album-id> <peer|principal> watch|change";
                let album = AlbumId::from(args.next().ok_or(usage)?);
                let peer = args.next().ok_or(usage)?.parse()?;
                Self::Share {
                    album,
                    peer,
                    role: parse_role(args.next())?,
                }
            }
            "unshare" => {
                let usage = "usage: unshare <album-id> <peer>";
                Self::Unshare {
                    album: AlbumId::from(args.next().ok_or(usage)?),
                    peer: args.next().ok_or(usage)?.parse()?,
                }
            }
            "me" => Self::parse_me(rest)?,
            "vouch" => Self::Vouch(rest.parse()?),
            "unvouch" => Self::Unvouch(rest.parse()?),
            "who" => Self::Who,
            "whoami" => Self::Whoami,
            "nearby" => Self::Nearby,
            "ls" => Self::Ls,
            "offered" => Self::Offered,
            "peers" => Self::Peers,
            "wait" => {
                let what = match args.next() {
                    Some("albums") => Count::Albums,
                    Some("photos") => Count::Photos,
                    Some("complete") => Count::Complete,
                    Some("thumbs") => Count::Thumbs,
                    Some("offered") => Count::Offered,
                    Some("nodes") => Count::Nodes,
                    _ => {
                        return Err(
                            "usage: wait albums|photos|complete|thumbs|offered|nodes <n>"
                                .to_owned(),
                        );
                    }
                };
                let at_least = args
                    .next()
                    .and_then(|n| n.parse().ok())
                    .ok_or("usage: wait <what> <n>")?;
                Self::Wait { what, at_least }
            }
            "quit" | "exit" => Self::Quit,
            _ => return Err(HELP.to_owned()),
        };
        Ok(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_documented_lines() {
        assert_eq!(
            Command::parse("album new Summer trip"),
            Ok(Command::NewAlbum {
                title: "Summer trip".to_owned()
            })
        );
        assert_eq!(
            Command::parse("link laptop"),
            Ok(Command::Link(PeerName::Device(Device::Laptop)))
        );
        assert_eq!(
            Command::parse("link 2"),
            Ok(Command::Link(PeerName::Nearby(2)))
        );
        assert!(Command::parse("link 0").is_err());
        assert!(Command::parse("link myko1:not-an-address").is_err());
        assert_eq!(
            Command::parse("unlink 3f9a2c1b0e"),
            Ok(Command::Unlink(PeerName::Endpoint("3f9a2c1b0e".to_owned())))
        );
        assert_eq!(
            Command::parse("share a1 home-box change"),
            Ok(Command::Share {
                album: AlbumId::from("a1"),
                peer: PeerName::Device(Device::HomeBox),
                role: PermissionRole::Full,
            })
        );
        assert_eq!(
            Command::parse("me new Ada Lovelace"),
            Ok(Command::MeNew {
                name: "Ada Lovelace".to_owned()
            })
        );
        assert_eq!(Command::parse("me join"), Ok(Command::MeJoin(None)));
        assert_eq!(
            Command::parse("me join laptop"),
            Ok(Command::MeJoin(Some(PeerName::Device(Device::Laptop))))
        );
        assert_eq!(
            Command::parse("vouch phone"),
            Ok(Command::Vouch(PeerName::Device(Device::Phone)))
        );
        assert_eq!(Command::parse("who"), Ok(Command::Who));
        assert!(Command::parse("me").is_err());
        assert!(Command::parse("share a1 home-box edit").is_err());
        assert_eq!(
            Command::parse("watch a1"),
            Ok(Command::Watch(AlbumId::from("a1")))
        );
        assert_eq!(
            Command::parse("caption abc a red door"),
            Ok(Command::Caption {
                photo: PhotoId::from("abc"),
                text: "a red door".to_owned()
            })
        );
        assert!(Command::parse("favorite abc maybe").is_err());
        assert_eq!(
            Command::parse("wait offered 1"),
            Ok(Command::Wait {
                what: Count::Offered,
                at_least: 1
            })
        );
        for retired in [
            "follow laptop",
            "copying laptop off",
            "thumbs",
            "follow-nearby 1",
        ] {
            assert!(Command::parse(retired).is_err(), "{retired} still parses");
        }
    }
}
