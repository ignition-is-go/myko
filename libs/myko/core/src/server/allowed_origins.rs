//! Which web pages a server answers.
//!
//! A browser names the page's origin on every request that page's script can
//! use to change something, and names the host the page asked for on every
//! request. A program sends no origin, or the address of the socket it opens.
//! So a server tells the pages it serves from the pages it does not without
//! asking who the user is.
//!
//! Anybody can point a name of their own at any address. A page opened by such
//! a name looks like the server's own, so a server that serves a caller who
//! has not signed in also looks at the name.

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Arc,
};

/// The origins whose pages a server answers besides its own.
///
/// [`check`](Self::check) holds the rule. The default lists nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AllowedOrigins(Arc<[WebOrigin]>);

/// Whether the caller of a request has signed in when it is served.
///
/// It is about the server's own check. A server cannot see that a proxy in
/// front of it signs people in, and other ways to it can lead past the proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignIn {
    /// The caller has, or is served nothing before that. A page under a foreign
    /// name brings no session, since a browser keeps those by name. A server
    /// that then serves the caller as an anonymous one checks again with
    /// [`Absent`](Self::Absent).
    Required,
    /// The caller is served without. A provider that admits anonymous callers
    /// does not change that.
    Absent,
}

/// Why a request is refused. Its text says what an operator sets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OriginRefusal {
    /// The page's origin is neither the server's own nor listed.
    Origin(String),
    /// The connection came in over loopback for a host that neither means
    /// this machine nor is the host of a listed origin.
    Host(String),
    /// The page went to a name that anybody could have pointed at the server,
    /// and its caller has not signed in.
    Name {
        /// The host asked for.
        host: String,
        /// The page's origin, where the request names it.
        origin: Option<String>,
    },
    /// The request names more than one origin or host.
    Repeated(&'static str),
}

impl fmt::Display for OriginRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = AllowedOrigins::ENV;
        match self {
            Self::Origin(origin) if origin == "null" => write!(
                f,
                "a page without an origin of its own (\"null\") asked; {list} cannot list it"
            ),
            Self::Origin(origin) => write!(
                f,
                "a page of origin {origin:?} asked; to serve it, add that origin to {list}"
            ),
            Self::Host(host) => write!(
                f,
                "a request over loopback asked for host {host:?}; to serve it, add the origin \
                 people open, such as https://<that host>, to {list}"
            ),
            Self::Name { host, origin } => {
                match origin {
                    Some(origin) => {
                        write!(f, "a page of origin {origin:?} asked for host {host:?}")?
                    }
                    None => write!(f, "a request asked for host {host:?}")?,
                }
                write!(
                    f,
                    " and its caller has not signed in; such a caller is served only at an IP \
                     address, a name without a dot, a .local name or a listed origin; to serve \
                     it, add the origin people open, such as https://<that host>, to {list}"
                )
            }
            Self::Repeated(header) => write!(f, "the request has more than one {header} header"),
        }
    }
}

impl std::error::Error for OriginRefusal {}

impl AllowedOrigins {
    /// The environment variable an operator sets.
    pub const ENV: &'static str = "MYKO_ALLOWED_ORIGINS";

    /// Read [`ENV`](Self::ENV). Unset or empty lists nothing.
    ///
    /// # Errors
    /// Returns what is wrong with an entry.
    pub fn from_env() -> Result<Self, String> {
        match std::env::var(Self::ENV) {
            Ok(list) => Self::parse(&list).map_err(|reason| format!("{} has {reason}", Self::ENV)),
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            Err(std::env::VarError::NotUnicode(_)) => {
                Err(format!("{} is not valid Unicode", Self::ENV))
            }
        }
    }

    /// Read a list of origins separated by commas, such as
    /// `https://console.example.com,http://127.0.0.1:8080`.
    ///
    /// An entry is `scheme://host` with a port where it is not the scheme's
    /// own. A desktop shell's own scheme is an origin too.
    ///
    /// # Errors
    /// Returns what is wrong with an entry. There is no wildcard, and `null`
    /// is no origin: any page can take it on.
    pub fn parse(list: &str) -> Result<Self, String> {
        list.split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                WebOrigin::parse(entry).ok_or_else(|| {
                    format!(
                        "the entry {entry:?}, which is no origin; write scheme://host or \
                         scheme://host:port, without a path or a wildcard"
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|origins| Self(origins.into()))
    }

    /// These origins and those of `other`.
    #[must_use]
    pub fn and(&self, other: &Self) -> Self {
        Self(self.0.iter().chain(other.0.iter()).cloned().collect())
    }

    /// Whether to serve a request with these `headers` that came in on the
    /// address `local` of this machine, at a listener with this `sign_in`.
    ///
    /// - A request that names an origin is served when that is a listed one, or
    ///   the origin the request itself went to.
    /// - Without sign-in, the origin the request went to counts only under a
    ///   host that nobody outside this network can point here: an IP address, a
    ///   name without a dot, a `.local` name, or the host of a listed origin.
    /// - A request without an origin comes from a program and is served. So
    ///   does one whose origin is a `ws` or `wss` address: some WebSocket
    ///   libraries send that, and no page has such an origin.
    /// - A request over loopback must also name an IP address, `localhost`, a
    ///   name under it, or the host of a listed origin.
    ///
    /// `X-Forwarded-Host` can only refuse. A proxy that replaces `Host` names
    /// there the host a page asked for, so it must pass where `Host` must. It
    /// never makes an origin the server's own, since a page can write it.
    /// Behind a proxy that does not keep `Host`, list the origin people open.
    ///
    /// # Errors
    /// Returns why the request is refused.
    pub fn check<'a>(
        &self,
        headers: impl IntoIterator<Item = (&'a str, &'a [u8])>,
        local: IpAddr,
        sign_in: SignIn,
    ) -> Result<(), OriginRefusal> {
        let asked = Asked::read(headers)?;
        if local.to_canonical().is_loopback()
            && let Some(host) = self.unknown_host(&asked, HostName::means_this_machine)
        {
            return Err(OriginRefusal::Host(host));
        }
        let Some(origin) = &asked.origin else {
            return Ok(());
        };
        let page = WebOrigin::parse(origin);
        if page.as_ref().is_some_and(|page| self.0.contains(page)) {
            return Ok(());
        }
        let went_to = asked.host.as_deref().and_then(Authority::parse);
        if !page
            .zip(went_to)
            .is_some_and(|(page, went_to)| page.is_at(&went_to))
        {
            return Err(OriginRefusal::Origin(origin.clone()));
        }
        match sign_in {
            SignIn::Required => Ok(()),
            SignIn::Absent => self.check_name(&asked),
        }
    }

    /// Whether a request with these `headers` names only hosts that nobody
    /// outside this network can point here, or listed ones.
    ///
    /// A browser names no origin when a page reads from its own, so
    /// [`check`](Self::check) lets that through. A route without sign-in that
    /// answers a plain `GET` with something private asks this as well. It then
    /// refuses programs that use such a name too.
    ///
    /// # Errors
    /// Returns why the request is refused.
    pub fn check_host<'a>(
        &self,
        headers: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    ) -> Result<(), OriginRefusal> {
        self.check_name(&Asked::read(headers)?)
    }

    fn check_name(&self, asked: &Asked) -> Result<(), OriginRefusal> {
        self.unknown_host(asked, HostName::is_local)
            .map_or(Ok(()), |host| {
                let origin = asked.origin.clone();
                Err(OriginRefusal::Name { host, origin })
            })
    }

    /// The first host asked for that is neither `known` nor listed. Every
    /// browser names a host, so a request without one is a program's.
    fn unknown_host(&self, asked: &Asked, known: fn(&HostName) -> bool) -> Option<String> {
        asked
            .host
            .iter()
            .chain(&asked.forwarded)
            .find(|host| {
                !Authority::parse(host).is_some_and(|authority| {
                    known(&authority.host)
                        || self.0.iter().any(|listed| listed.at.host == authority.host)
                })
            })
            .cloned()
    }
}

/// What a request says of the page it comes from and the host it went to.
#[derive(Default)]
struct Asked {
    /// Absent for a program, also for one that names a socket's address.
    origin: Option<String>,
    host: Option<String>,
    forwarded: Vec<String>,
}

impl Asked {
    fn read<'a>(
        headers: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    ) -> Result<Self, OriginRefusal> {
        let mut asked = Self::default();
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("x-forwarded-host") {
                let hosts = String::from_utf8_lossy(value);
                asked
                    .forwarded
                    .extend(hosts.split(',').map(|host| host.trim().to_owned()));
                continue;
            }
            let (slot, header) = if name.eq_ignore_ascii_case("origin") {
                (&mut asked.origin, "Origin")
            } else if name.eq_ignore_ascii_case("host") {
                (&mut asked.host, "Host")
            } else {
                continue;
            };
            let value = String::from_utf8_lossy(value).trim().to_owned();
            if slot.replace(value).is_some() {
                return Err(OriginRefusal::Repeated(header));
            }
        }
        asked.origin = asked.origin.filter(|origin| !is_socket_address(origin));
        Ok(asked)
    }
}

/// Whether an `Origin` is the address of a WebSocket. A page's origin has the
/// scheme that the page was loaded with, and nothing loads a page from these.
fn is_socket_address(origin: &str) -> bool {
    origin.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("ws") || scheme.eq_ignore_ascii_case("wss")
    })
}

/// One origin, in the one form that compares equal.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WebOrigin {
    scheme: String,
    at: Authority,
}

impl WebOrigin {
    fn parse(text: &str) -> Option<Self> {
        let (scheme, authority) = text.split_once("://")?;
        let named = scheme.starts_with(|first: char| first.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if !named {
            return None;
        }
        let scheme = scheme.to_ascii_lowercase();
        let mut at = Authority::parse(authority)?;
        at.port = at.port.or_else(|| default_port(&scheme));
        Some(Self { scheme, at })
    }

    /// Whether a request to `authority` went to this origin. The connection
    /// does not tell whether a proxy took TLS off, so http and https both can.
    fn is_at(&self, authority: &Authority) -> bool {
        default_port(&self.scheme).is_some_and(|port| {
            self.at.host == authority.host && self.at.port == authority.port.or(Some(port))
        })
    }
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Authority {
    host: HostName,
    port: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HostName {
    Name(String),
    V4(Ipv4Addr),
    V6(Ipv6Addr),
}

impl Authority {
    fn parse(text: &str) -> Option<Self> {
        let (host, rest) = if let Some(bracketed) = text.strip_prefix('[') {
            let (address, rest) = bracketed.split_once(']')?;
            (HostName::V6(address.parse().ok()?), rest)
        } else {
            let end = text.find(':').unwrap_or(text.len());
            let (name, rest) = text.split_at(end);
            let plain = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'));
            if !plain {
                return None;
            }
            let host = name
                .parse()
                .map_or_else(|_| HostName::Name(name.to_ascii_lowercase()), HostName::V4);
            (host, rest)
        };
        let port = match rest.strip_prefix(':') {
            Some(digits) if digits.bytes().all(|digit| digit.is_ascii_digit()) => {
                Some(digits.parse().ok()?)
            }
            None if rest.is_empty() => None,
            _ => return None,
        };
        Some(Self { host, port })
    }
}

impl HostName {
    /// Whether a request over loopback for this host was meant for this
    /// machine. No name was looked up for an address, and browsers resolve
    /// `localhost` and the names under it without asking a server.
    fn means_this_machine(&self) -> bool {
        match self {
            Self::V4(_) | Self::V6(_) => true,
            Self::Name(name) => {
                let name = name.strip_suffix('.').unwrap_or(name);
                name == "localhost" || name.ends_with(".localhost")
            }
        }
    }

    /// Whether nobody outside this network can point this host at a server:
    /// public DNS serves no name without a dot and none under `.local`.
    fn is_local(&self) -> bool {
        self.means_this_machine()
            || matches!(self, Self::Name(name) if {
                let name = name.strip_suffix('.').unwrap_or(name);
                !name.is_empty()
                    && name.rsplit_once('.').is_none_or(|(_, last)| last == "local")
            })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    const NETWORK: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7));

    fn ask(
        list: &str,
        local: IpAddr,
        host: Option<&str>,
        origin: Option<&str>,
    ) -> Result<(), OriginRefusal> {
        ask_with(SignIn::Required, list, local, host, origin)
    }

    fn ask_with(
        sign_in: SignIn,
        list: &str,
        local: IpAddr,
        host: Option<&str>,
        origin: Option<&str>,
    ) -> Result<(), OriginRefusal> {
        let headers = [("hOST", host), ("ORIGIN", origin)];
        AllowedOrigins::parse(list).unwrap().check(
            headers
                .iter()
                .filter_map(|(name, value)| Some((*name, (*value)?.as_bytes()))),
            local,
            sign_in,
        )
    }

    fn name(host: &str, origin: Option<&str>) -> Result<(), OriginRefusal> {
        Err(OriginRefusal::Name {
            host: host.into(),
            origin: origin.map(Into::into),
        })
    }

    #[test]
    fn a_program_names_no_origin_and_is_served() {
        for local in [LOOPBACK, NETWORK] {
            assert_eq!(ask("", local, Some("127.0.0.1:5155"), None), Ok(()));
            assert_eq!(ask("", local, None, None), Ok(()));
        }
        for sign_in in [SignIn::Required, SignIn::Absent] {
            let program = ask_with(sign_in, "", NETWORK, Some("store.example.com:5155"), None);
            assert_eq!(program, Ok(()));
        }
    }

    #[test]
    fn a_socket_address_as_origin_comes_from_a_program() {
        for (host, origin) in [
            ("store.example.com:5155", "ws://store.example.com:5155"),
            ("store.example.com", "wss://store.example.com:443"),
            ("store.example.com", "WSS://store.example.com"),
            ("192.0.2.7:5155", "ws://192.0.2.7:5155"),
            // A program behind a proxy names the address that it opened.
            ("192.0.2.7:5155", "wss://store.example.com"),
        ] {
            for sign_in in [SignIn::Required, SignIn::Absent] {
                let program = ask_with(sign_in, "", NETWORK, Some(host), Some(origin));
                assert_eq!(program, Ok(()), "{host} {origin}");
            }
        }
        // What holds for every program over loopback holds for this one.
        let ask = |host| ask("", LOOPBACK, Some(host), Some("ws://127.0.0.1:5155"));
        assert_eq!(ask("127.0.0.1:5155"), Ok(()));
        assert_eq!(
            ask("other.test:5155"),
            Err(OriginRefusal::Host("other.test:5155".into()))
        );
        // Only these two schemes are a socket's.
        for origin in [
            "wsx://store",
            "ws:store",
            "ws",
            "http+ws://store",
            "sws://store",
        ] {
            let page = ask_with(SignIn::Required, "", NETWORK, Some("store"), Some(origin));
            assert_eq!(page, Err(OriginRefusal::Origin(origin.into())));
        }
    }

    #[test]
    fn a_page_is_served_at_its_own_origin() {
        for (host, origin) in [
            ("store.example.com", "https://store.example.com"),
            ("store.example.com", "http://store.example.com"),
            ("store.example.com:443", "https://store.example.com"),
            ("store.example.com", "https://store.example.com:443"),
            ("Store.Example.COM", "HTTPS://store.example.com"),
            ("192.0.2.7:5155", "http://192.0.2.7:5155"),
            ("[2001:db8::7]:5155", "http://[2001:DB8:0::7]:5155"),
        ] {
            assert_eq!(
                ask("", NETWORK, Some(host), Some(origin)),
                Ok(()),
                "{origin}"
            );
        }
    }

    #[test]
    fn without_sign_in_a_page_is_served_only_where_no_stranger_can_name_the_server() {
        let own = |list, host: &str| {
            let origin = format!("http://{host}");
            ask_with(SignIn::Absent, list, NETWORK, Some(host), Some(&origin))
        };
        for host in [
            "192.0.2.7:5155",
            "[2001:db8::7]:5155",
            "store:5155",
            "Store",
            "store.",
            "store.local:5155",
            "a.store.LOCAL.",
            "localhost:5155",
            "store.localhost",
        ] {
            assert_eq!(own("", host), Ok(()), "{host}");
        }
        for host in [
            "store.example.com:5155",
            "store.example.com.",
            "example.com",
            "store.local.example.com",
            "store.notlocal",
            "192.0.2.7.example.com",
            "1.2.3",
            ".",
            "..",
        ] {
            assert_eq!(own("", host), name(host, Some(&format!("http://{host}"))));
            assert!(own("https://other.example.com", host).is_err());
        }
        // The operator vouches for a name, whatever port or scheme is listed.
        let list = "https://store.example.com";
        assert_eq!(own(list, "store.example.com:5155"), Ok(()));
        assert!(own(list, "sub.store.example.com").is_err());
        // A listed page may be served from a host that is not listed.
        let listed = ask_with(
            SignIn::Absent,
            list,
            NETWORK,
            Some("api.example.com"),
            Some(list),
        );
        assert_eq!(listed, Ok(()));
        // An origin that is not the server's own says so.
        let other = ask_with(
            SignIn::Absent,
            "",
            NETWORK,
            Some("store.example.com"),
            Some("https://other.example.com"),
        );
        assert!(matches!(other, Err(OriginRefusal::Origin(_))));
    }

    #[test]
    fn without_sign_in_a_forwarded_name_is_looked_at_too() {
        let ask = |forwarded: &str, sign_in| {
            let headers = [
                ("Host", b"192.0.2.7".as_slice()),
                ("Origin", b"http://192.0.2.7"),
                ("X-Forwarded-Host", forwarded.as_bytes()),
            ];
            AllowedOrigins::default().check(headers, NETWORK, sign_in)
        };
        assert_eq!(ask("192.0.2.7", SignIn::Absent), Ok(()));
        assert_eq!(ask("other.test", SignIn::Required), Ok(()));
        assert_eq!(
            ask("other.test", SignIn::Absent),
            name("other.test", Some("http://192.0.2.7"))
        );
    }

    #[test]
    fn a_route_can_ask_for_a_known_host_without_an_origin() {
        let ask = |header: &str, host: &str| {
            AllowedOrigins::parse("https://store.example.com")
                .unwrap()
                .check_host([(header, host.as_bytes())])
        };
        for host in ["192.0.2.7:5155", "store", "store.example.com:5155"] {
            assert_eq!(ask("Host", host), Ok(()), "{host}");
        }
        for header in ["Host", "X-Forwarded-Host"] {
            assert_eq!(ask(header, "other.test"), name("other.test", None));
        }
        assert_eq!(ask("Accept", "other.test"), Ok(()));
    }

    #[test]
    fn a_page_of_another_origin_is_refused() {
        for (host, origin) in [
            ("store.example.com", "https://other.example.com"),
            ("store.example.com", "https://store.example.com:8443"),
            ("store.example.com:8080", "http://store.example.com"),
            ("store.example.com", "https://store.example.com.other.test"),
            ("store.example.com", "https://other.test/store.example.com"),
            ("store.example.com", "https://a@store.example.com"),
            ("store.example.com", "app://store.example.com"),
            ("store.example.com", "store.example.com"),
            ("store.example.com", "null"),
            ("store.example.com", ""),
            ("null", "null"),
        ] {
            let refusal = ask("", NETWORK, Some(host), Some(origin));
            assert_eq!(refusal, Err(OriginRefusal::Origin(origin.into())));
        }
        let no_host = ask("", NETWORK, None, Some("https://store.example.com"));
        assert!(no_host.is_err());
    }

    #[test]
    fn a_listed_origin_is_served_whatever_host_a_proxy_names() {
        let list = "https://ui.example.com, http://127.0.0.1:8080,tauri://localhost";
        for origin in [
            "https://ui.example.com",
            "http://127.0.0.1:8080",
            "tauri://localhost",
        ] {
            assert_eq!(
                ask(list, LOOPBACK, Some("127.0.0.1:5155"), Some(origin)),
                Ok(())
            );
        }
        for origin in [
            "http://ui.example.com",
            "https://ui.example.com:8443",
            "http://127.0.0.1:8081",
            "http://localhost:8080",
            "tauri://other",
            "https://sub.ui.example.com",
        ] {
            assert!(
                ask(list, LOOPBACK, Some("127.0.0.1:5155"), Some(origin)).is_err(),
                "{origin}"
            );
        }
    }

    #[test]
    fn loopback_serves_only_hosts_that_mean_loopback_or_are_listed() {
        for host in [
            "localhost:5155",
            "LocalHost",
            "localhost.:5155",
            "store.localhost:5155",
            "127.0.0.1:5155",
            "127.9.9.9",
            "[::1]:5155",
            "[::ffff:127.0.0.1]:5155",
            "0.0.0.0:5155",
            "[::]:5155",
            "192.0.2.7:5155",
        ] {
            assert_eq!(ask("", LOOPBACK, Some(host), None), Ok(()), "{host}");
        }
        for host in [
            "other.test:5155",
            "localhost.other.test",
            "notlocalhost",
            "127.0.0.1.other.test",
            "0.0.0.0.other.test",
            "store:5155",
            "store.local:5155",
            "",
            "a b",
        ] {
            let own = format!("http://{host}");
            for origin in [None, Some(own.as_str())] {
                let refusal = ask("", LOOPBACK, Some(host), origin);
                assert_eq!(refusal, Err(OriginRefusal::Host(host.into())));
            }
        }
        let list = "https://store.example.com";
        for origin in [None, Some("https://store.example.com")] {
            assert_eq!(
                ask(list, LOOPBACK, Some("store.example.com"), origin),
                Ok(())
            );
        }
        let mapped = "::ffff:127.0.0.1".parse().unwrap();
        for local in [IpAddr::V6(Ipv6Addr::LOCALHOST), mapped] {
            assert!(ask("", local, Some("other.test"), None).is_err());
        }
    }

    #[test]
    fn a_forwarded_host_refuses_and_never_admits() {
        let ask = |local, forwarded: &str, origin: Option<&str>| {
            let mut headers = vec![
                ("Host", b"127.0.0.1".as_slice()),
                ("X-Forwarded-Host", forwarded.as_bytes()),
            ];
            headers.extend(origin.map(|origin| ("Origin", origin.as_bytes())));
            AllowedOrigins::parse("https://store.example.com")
                .unwrap()
                .check(headers, local, SignIn::Required)
        };
        for served in ["localhost:8080", "store.example.com", "localhost, [::1]:80"] {
            assert_eq!(ask(LOOPBACK, served, None), Ok(()), "{served}");
        }
        for foreign in ["other.test:8080", "localhost, other.test", ""] {
            assert!(ask(LOOPBACK, foreign, None).is_err(), "{foreign}");
            assert_eq!(ask(NETWORK, foreign, None), Ok(()));
        }
        for local in [LOOPBACK, NETWORK] {
            let page = ask(local, "localhost:8080", Some("http://localhost:8080"));
            assert!(page.is_err());
        }
    }

    #[test]
    fn a_second_origin_or_host_is_refused() {
        let list = AllowedOrigins::default();
        for name in ["Origin", "Host"] {
            let headers = [(name, b"localhost".as_slice()), (name, b"localhost")];
            assert_eq!(
                list.check(headers, LOOPBACK, SignIn::Required),
                Err(OriginRefusal::Repeated(name))
            );
        }
    }

    #[test]
    fn a_list_names_origins_and_nothing_wider() {
        for entry in [
            "*",
            "null",
            "https://*",
            "https://*.example.com",
            "example.com",
            "https://example.com/",
            "https://example.com/path",
            "https://a@example.com",
            "https://example.com:port",
            "https://example.com:+80",
            "https://example.com:99999",
            "https://[::1",
            "https://",
            "file://",
            "://example.com",
        ] {
            let error = AllowedOrigins::parse(&format!("https://ok.example.com,{entry}"));
            assert!(error.unwrap_err().contains(&format!("{entry:?}")));
        }
        assert_eq!(AllowedOrigins::parse(" , "), Ok(AllowedOrigins::default()));
    }

    #[test]
    fn a_refusal_names_the_origin_and_the_setting() {
        for refusal in [
            ask("", NETWORK, Some("a.test"), Some("https://b.test")),
            ask("", LOOPBACK, Some("b.test"), None),
            ask_with(
                SignIn::Absent,
                "",
                NETWORK,
                Some("b.test"),
                Some("http://b.test"),
            ),
            AllowedOrigins::default().check_host([("Host", b"b.test".as_slice())]),
        ] {
            let text = refusal.unwrap_err().to_string();
            assert!(text.contains("b.test") && text.contains(AllowedOrigins::ENV));
        }
        let origin = Some("https://b.test:8443");
        let refusal = ask_with(SignIn::Absent, "", NETWORK, Some("b.test:8443"), origin);
        let text = refusal.unwrap_err().to_string();
        assert!(text.contains("\"https://b.test:8443\"") && text.contains("signed in"));
    }
}
