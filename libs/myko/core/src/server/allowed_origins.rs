//! Which web pages a server answers.
//!
//! A browser names the page's origin on every request that page's script can
//! use to change something, and names the host the page asked for on every
//! request. A program sends no origin. So a server tells the pages it serves
//! from the pages it does not without asking who the user is.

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

/// Why a request is refused. Its text says what an operator sets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OriginRefusal {
    /// The page's origin is neither the server's own nor listed.
    Origin(String),
    /// The connection came in over loopback for a host that neither means
    /// loopback nor is the host of a listed origin.
    Host(String),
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
    /// address `local` of this machine.
    ///
    /// - A request that names an origin is served when that is the origin the
    ///   request itself went to, or a listed one.
    /// - A request without an origin comes from a program and is served.
    /// - A request over loopback must also name a host that means loopback, or
    ///   the host of a listed origin. A foreign name can resolve to loopback,
    ///   and its page would then pass as the server's own.
    ///
    /// `X-Forwarded-Host` can only refuse. A proxy on this machine that
    /// replaces `Host` names there the host a page asked for, so over loopback
    /// it must be a served one too. It never makes an origin the server's own,
    /// since a page can write it. Behind a proxy that does not keep `Host`,
    /// list the origin people open.
    ///
    /// # Errors
    /// Returns why the request is refused.
    pub fn check<'a>(
        &self,
        headers: impl IntoIterator<Item = (&'a str, &'a [u8])>,
        local: IpAddr,
    ) -> Result<(), OriginRefusal> {
        let (mut origin, mut host) = (None, None);
        let mut forwarded = Vec::new();
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("x-forwarded-host") {
                let hosts = String::from_utf8_lossy(value);
                forwarded.extend(hosts.split(',').map(|host| host.trim().to_owned()));
                continue;
            }
            let (slot, header) = if name.eq_ignore_ascii_case("origin") {
                (&mut origin, "Origin")
            } else if name.eq_ignore_ascii_case("host") {
                (&mut host, "Host")
            } else {
                continue;
            };
            let value = String::from_utf8_lossy(value).trim().to_owned();
            if slot.replace(value).is_some() {
                return Err(OriginRefusal::Repeated(header));
            }
        }
        let authority = host.as_deref().and_then(Authority::parse);

        // Every browser names a host, so a request without one is a program's.
        if local.to_canonical().is_loopback()
            && let Some(host) = host
                .into_iter()
                .chain(forwarded)
                .find(|host| !self.serves_over_loopback(host))
        {
            return Err(OriginRefusal::Host(host));
        }

        let Some(origin) = origin else {
            return Ok(());
        };
        let served = WebOrigin::parse(&origin).is_some_and(|page| {
            self.0.contains(&page) || authority.is_some_and(|authority| page.is_at(&authority))
        });
        if served {
            Ok(())
        } else {
            Err(OriginRefusal::Origin(origin))
        }
    }

    fn serves_over_loopback(&self, host: &str) -> bool {
        Authority::parse(host).is_some_and(|authority| {
            authority.host.is_loopback()
                || self.0.iter().any(|listed| listed.at.host == authority.host)
        })
    }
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
    /// Whether every machine takes this host for itself. Browsers resolve
    /// `localhost` and the names under it to loopback without asking a server.
    fn is_loopback(&self) -> bool {
        match self {
            Self::V4(address) => address.is_loopback(),
            Self::V6(address) => IpAddr::V6(*address).to_canonical().is_loopback(),
            Self::Name(name) => {
                let name = name.strip_suffix('.').unwrap_or(name);
                name == "localhost" || name.ends_with(".localhost")
            }
        }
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
        let headers = [("hOST", host), ("ORIGIN", origin)];
        AllowedOrigins::parse(list).unwrap().check(
            headers
                .iter()
                .filter_map(|(name, value)| Some((*name, (*value)?.as_bytes()))),
            local,
        )
    }

    #[test]
    fn a_program_names_no_origin_and_is_served() {
        for local in [LOOPBACK, NETWORK] {
            assert_eq!(ask("", local, Some("127.0.0.1:5155"), None), Ok(()));
            assert_eq!(ask("", local, None, None), Ok(()));
        }
        assert_eq!(ask("", NETWORK, Some("store.internal:5155"), None), Ok(()));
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
        ] {
            assert_eq!(ask("", LOOPBACK, Some(host), None), Ok(()), "{host}");
        }
        for host in [
            "other.test:5155",
            "localhost.other.test",
            "notlocalhost",
            "127.0.0.1.other.test",
            "192.0.2.7:5155",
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
                .check(headers, local)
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
                list.check(headers, LOOPBACK),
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
        ] {
            let text = refusal.unwrap_err().to_string();
            assert!(text.contains("b.test") && text.contains(AllowedOrigins::ENV));
        }
    }
}
