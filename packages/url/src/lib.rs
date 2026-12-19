//! URL parsing for daemon endpoints, web links and local files. Special
//! schemes serialize internationalized domains as lowercase ASCII using
//! NFC and Punycode. This is not full UTS #46 mapping or validation.
use std::borrow::Cow;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

mod authority;
mod encoding;
#[cfg(not(target_arch = "wasm32"))]
mod file;
pub mod form_urlencoded;
mod parser;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Host<S = String> {
    Domain(S),
    Ipv4(Ipv4Addr),
    Ipv6(Ipv6Addr),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    EmptyHost,
    InvalidPort,
    InvalidIpv4Address,
    InvalidIpv6Address,
    InvalidDomainCharacter,
    RelativeUrlWithoutBase,
    RelativeUrlWithCannotBeABaseBase,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::EmptyHost => "empty host",
            Self::InvalidPort => "invalid port number",
            Self::InvalidIpv4Address => "invalid IPv4 address",
            Self::InvalidIpv6Address => "invalid IPv6 address",
            Self::InvalidDomainCharacter => "invalid domain character",
            Self::RelativeUrlWithoutBase => "relative URL without a base",
            Self::RelativeUrlWithCannotBeABaseBase => "relative URL with a cannot-be-a-base base",
        })
    }
}

impl std::error::Error for ParseError {}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        "ftp" => Some(21),
        _ => None,
    }
}

/// Components are slices of one canonical serialization. The query and
/// fragment offsets point at their delimiters, or at the next component.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Url {
    text: String,
    scheme_end: usize,
    host_start: usize,
    host_end: usize,
    host: Option<Host<()>>,
    port: Option<u16>,
    path_start: usize,
    query_start: usize,
    fragment_start: usize,
}

impl Url {
    pub fn parse(input: &str) -> Result<Self, ParseError> {
        parser::parse(input, None)
    }

    pub fn join(&self, input: &str) -> Result<Self, ParseError> {
        parser::parse(input, Some(self))
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn scheme(&self) -> &str {
        &self.text[..self.scheme_end]
    }

    fn special(&self) -> bool {
        self.scheme() == "file" || default_port(self.scheme()).is_some()
    }

    fn user_info(&self) -> &str {
        let start = self.scheme_end + 3;
        if self.host_start > start {
            &self.text[start..self.host_start - 1]
        } else {
            ""
        }
    }

    pub fn username(&self) -> &str {
        let info = self.user_info();
        info.split_once(':').map_or(info, |(name, _)| name)
    }

    pub fn password(&self) -> Option<&str> {
        self.user_info()
            .split_once(':')
            .map(|(_, password)| password)
    }

    pub fn host(&self) -> Option<Host<&str>> {
        Some(match self.host? {
            Host::Domain(()) => Host::Domain(&self.text[self.host_start..self.host_end]),
            Host::Ipv4(ip) => Host::Ipv4(ip),
            Host::Ipv6(ip) => Host::Ipv6(ip),
        })
    }

    pub fn host_str(&self) -> Option<&str> {
        self.host
            .map(|_| &self.text[self.host_start..self.host_end])
    }

    pub fn host_port(&self) -> &str {
        if self.host.is_some() {
            &self.text[self.host_start..self.path_start]
        } else {
            ""
        }
    }

    pub fn port(&self) -> Option<u16> {
        self.port
    }

    pub fn port_or_known_default(&self) -> Option<u16> {
        self.port.or_else(|| default_port(self.scheme()))
    }

    pub fn path(&self) -> &str {
        &self.text[self.path_start..self.query_start]
    }

    pub fn path_and_query(&self) -> &str {
        &self.text[self.path_start..self.fragment_start]
    }

    pub fn query(&self) -> Option<&str> {
        self.text[self.query_start..self.fragment_start].strip_prefix('?')
    }

    pub fn fragment(&self) -> Option<&str> {
        self.text[self.fragment_start..].strip_prefix('#')
    }

    pub fn query_pairs(&self) -> impl Iterator<Item = (Cow<'_, str>, Cow<'_, str>)> {
        self.query()
            .unwrap_or_default()
            .split('&')
            .filter(|s| !s.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (
                    form_urlencoded::component(key),
                    form_urlencoded::component(value),
                )
            })
    }

    /// Return the first value and remove every occurrence of the decoded key.
    pub fn take_query_param(&mut self, key: &str) -> Option<String> {
        let value = self.query_pairs().find(|(k, _)| k == key)?.1.into_owned();
        let mut rest = String::new();
        for (k, v) in self.query_pairs() {
            if k != key {
                form_urlencoded::append_pair(&mut rest, &k, &v);
            }
        }
        self.set_query((!rest.is_empty()).then_some(&rest));
        Some(value)
    }

    pub fn origin_ascii(&self) -> String {
        if default_port(self.scheme()).is_some() {
            format!("{}://{}", self.scheme(), self.host_port())
        } else if self.scheme() == "blob"
            && let Ok(inner) = Self::parse(self.path())
            && matches!(inner.scheme(), "http" | "https")
        {
            inner.origin_ascii()
        } else {
            "null".into()
        }
    }
}

impl FromStr for Url {
    type Err = ParseError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input)
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl From<Url> for String {
    fn from(url: Url) -> Self {
        url.text
    }
}
