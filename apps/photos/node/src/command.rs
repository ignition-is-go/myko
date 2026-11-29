//! The one command set. Headless lines and TUI keys both become a [`Command`] and run through
//! [`crate::app::App::run`], so the terminal and scripts exercise the same operations.

use std::path::PathBuf;

use myko_node::NativeNodeDescriptor;
use myko_photos_core::{AlbumId, Copying, Device, Favorite, PhotoId};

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
    Thumbs,
    Follow(Device),
    /// Follows the node a pasted `whoami` line names; needs no shared folder.
    FollowAddress(NativeNodeDescriptor),
    /// Prints this node's address as one line for another node's `follow-address`.
    Whoami,
    /// Lists nodes seen through LAN discovery, numbered for `follow-nearby`.
    Nearby,
    /// Follows entry `n` (from 1) of the last `nearby` listing order.
    FollowNearby(usize),
    Copying(PeerName, Copying),
    Unfollow(PeerName),
    Ls,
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

/// A followed peer as the user names it: a device with a `.peer` file, or the short endpoint id `peers` shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerName {
    Device(Device),
    Endpoint(String),
}

impl std::fmt::Display for PeerName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Device(device) => device.fmt(formatter),
            Self::Endpoint(short) => formatter.write_str(short),
        }
    }
}

impl std::str::FromStr for PeerName {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("missing peer name".to_owned());
        }
        Ok(text
            .parse()
            .map_or_else(|_| Self::Endpoint(text.to_owned()), Self::Device))
    }
}

/// What `wait` counts across every album this node holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Count {
    Albums,
    Photos,
    /// Photos whose original chunks are all on this node.
    Complete,
    Thumbs,
}

pub const HELP: &str = "commands: album new <title> | album use <id> | add <path>|next | caption <photo-id> <text> | favorite <photo-id> on|off | \
                        thumbs | follow <device> | whoami | follow-address <text> | nearby | follow-nearby <n> | \
                        copying <peer> on|off | unfollow <peer> | ls | peers | wait albums|photos|complete|thumbs <n> | quit";

impl Command {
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
            "thumbs" => Self::Thumbs,
            "follow" => Self::Follow(device_arg(args.next())?),
            "follow-address" => Self::FollowAddress(myko_photos_harness::parse_address(rest)?),
            "whoami" => Self::Whoami,
            "nearby" => Self::Nearby,
            "follow-nearby" => Self::FollowNearby(
                args.next()
                    .and_then(|n| n.parse().ok())
                    .filter(|&n| n > 0)
                    .ok_or("usage: follow-nearby <n> (from 1, as `nearby` lists them)")?,
            ),
            "unfollow" => Self::Unfollow(args.next().ok_or("usage: unfollow <peer>")?.parse()?),
            "copying" => Self::Copying(
                args.next().ok_or("usage: copying <peer> on|off")?.parse()?,
                args.next().ok_or("usage: copying <peer> on|off")?.parse()?,
            ),
            "ls" => Self::Ls,
            "peers" => Self::Peers,
            "wait" => {
                let what = match args.next() {
                    Some("albums") => Count::Albums,
                    Some("photos") => Count::Photos,
                    Some("complete") => Count::Complete,
                    Some("thumbs") => Count::Thumbs,
                    _ => return Err("usage: wait albums|photos|complete|thumbs <n>".to_owned()),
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

fn device_arg(arg: Option<&str>) -> Result<Device, String> {
    arg.ok_or_else(|| "missing device name".to_owned())?.parse()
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
            Command::parse("copying laptop off"),
            Ok(Command::Copying(
                PeerName::Device(Device::Laptop),
                Copying::Off
            ))
        );
        assert_eq!(
            Command::parse("caption abc a red door"),
            Ok(Command::Caption {
                photo: PhotoId::from("abc"),
                text: "a red door".to_owned()
            })
        );
        assert_eq!(
            Command::parse("favorite abc on"),
            Ok(Command::Favorite {
                photo: PhotoId::from("abc"),
                favorite: Favorite::Marked
            })
        );
        assert!(Command::parse("favorite abc maybe").is_err());
        assert_eq!(
            Command::parse("wait photos 2"),
            Ok(Command::Wait {
                what: Count::Photos,
                at_least: 2
            })
        );
        assert!(Command::parse("follow fridge").is_err());
        assert_eq!(
            Command::parse("unfollow 3f9a2c1b0e"),
            Ok(Command::Unfollow(PeerName::Endpoint(
                "3f9a2c1b0e".to_owned()
            )))
        );
        assert_eq!(
            Command::parse("follow-nearby 2"),
            Ok(Command::FollowNearby(2))
        );
        assert!(Command::parse("follow-nearby 0").is_err());
        assert!(Command::parse("follow-address not-an-address").is_err());
    }
}
