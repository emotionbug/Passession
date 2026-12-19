use base64::{prelude::BASE64_STANDARD, write::EncoderWriter};
use hyper::{Uri, header::HeaderValue};
use percent_encoding::percent_decode_str;
use psess_url::{Host, Url};
use std::{ffi::OsString, io::Write, net::IpAddr};

#[derive(Default)]
pub(super) struct Proxies {
    http: Option<Result<Proxy, &'static str>>,
    https: Option<Result<Proxy, &'static str>>,
    all: Option<Result<Proxy, &'static str>>,
    no: String,
}

pub(super) struct Proxy {
    pub endpoint: Url,
    pub authorization: Option<HeaderValue>,
}

impl Proxies {
    pub fn read(env: impl Fn(&str) -> Option<OsString>) -> Self {
        // CGI headers can appear as environment variables. Disable discovery entirely there.
        if env("REQUEST_METHOD").is_some() {
            return Self::default();
        }
        let get = |name| env(name).and_then(|s| s.into_string().ok());
        // An empty uppercase setting still shadows its lowercase counterpart.
        let first = |upper, lower| get(upper).or_else(|| get(lower)).unwrap_or_default();
        let proxy = |upper, lower| {
            let value = first(upper, lower);
            (!value.is_empty()).then(|| Proxy::parse(&value))
        };
        let mut no = first("NO_PROXY", "no_proxy");
        no.make_ascii_lowercase();
        Self {
            http: proxy("HTTP_PROXY", "http_proxy"),
            https: proxy("HTTPS_PROXY", "https_proxy"),
            all: proxy("ALL_PROXY", "all_proxy"),
            no,
        }
    }

    pub fn for_url(&self, url: &Url) -> Result<Option<&Proxy>, &'static str> {
        let setting = match url.scheme() {
            "http" => &self.http,
            "https" => &self.https,
            _ => return Ok(None),
        };
        let Some(proxy) = setting.as_ref().or(self.all.as_ref()) else {
            return Ok(None);
        };
        let host = url.host().ok_or("Missing HTTP host")?;
        let bypass = self.no.split(',').map(str::trim).any(|rule| match host {
            // The wildcard applies to names only; numeric hosts use IP rules exclusively.
            Host::Domain(domain) => {
                let suffix = rule.strip_prefix('.').unwrap_or(rule);
                !rule.is_empty()
                    && (rule == "*"
                        || domain == suffix
                        || domain
                            .strip_suffix(suffix)
                            .is_some_and(|prefix| prefix.ends_with('.')))
            }
            Host::Ipv4(ip) => matches_ip(ip.into(), rule),
            Host::Ipv6(ip) => matches_ip(ip.into(), rule),
        });
        // Only an explicit exclusion may bypass a selected but unusable proxy.
        if bypass {
            Ok(None)
        } else {
            proxy.as_ref().map(Some).map_err(|&reason| reason)
        }
    }
}

fn matches_ip(host: IpAddr, rule: &str) -> bool {
    let Some((addr, bits)) = rule.split_once('/') else {
        return rule.parse::<IpAddr>() == Ok(host);
    };
    if bits.len() > if host.is_ipv4() { 2 } else { 3 } || !bits.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let Ok(bits) = bits.parse::<u32>() else {
        return false;
    };
    let common = match (host, addr.parse::<IpAddr>()) {
        (IpAddr::V4(a), Ok(IpAddr::V4(b))) => (a.to_bits() ^ b.to_bits()).leading_zeros(),
        (IpAddr::V6(a), Ok(IpAddr::V6(b))) => (a.to_bits() ^ b.to_bits()).leading_zeros(),
        _ => return false,
    };
    common >= bits
}

impl Proxy {
    fn parse(value: &str) -> Result<Self, &'static str> {
        const INVALID: &str = "Invalid HTTP proxy URL";
        let uri = value.parse::<Uri>().map_err(|_| INVALID)?;
        let scheme = uri.scheme_str().unwrap_or("http");
        if !matches!(scheme, "http" | "https") {
            return Err("Unsupported HTTP proxy scheme");
        }
        let authority = uri.authority().ok_or(INVALID)?.as_str();
        let (authorization, host) = match authority.split_once('@') {
            Some((info, host)) => (Some(basic_auth(info)), host),
            None => (None, authority),
        };
        let endpoint = Url::parse(&format!("{scheme}://{host}/")).map_err(|_| INVALID)?;
        Ok(Self {
            endpoint,
            authorization,
        })
    }
}

fn basic_auth(info: &str) -> HeaderValue {
    let (user, password) = info.split_once(':').unwrap_or((info, ""));
    let user = percent_decode_str(user).decode_utf8_lossy();
    let password = percent_decode_str(password).decode_utf8_lossy();
    let mut bytes = b"Basic ".to_vec();
    write!(
        EncoderWriter::new(&mut bytes, &BASE64_STANDARD),
        "{user}:{password}"
    )
    .expect("write to Vec");
    let mut value =
        HeaderValue::from_maybe_shared(bytes::Bytes::from(bytes)).expect("base64 header");
    value.set_sensitive(true);
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(vars: &[(&str, &str)]) -> Proxies {
        Proxies::read(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, v)| (*v).into())
        })
    }

    #[test]
    fn scheme_settings_shadow_lowercase_and_fall_back_to_all_unless_cgi() {
        let settings = [
            ("HTTP_PROXY", ""),
            ("http_proxy", "other:8080"),
            ("HTTPS_PROXY", "http://us%65r:p%61ss@secure:3128/ignored"),
            ("https_proxy", "other:8080"),
            ("all_proxy", "fallback:8000"),
        ];
        let http = Url::parse("http://example.com").unwrap();
        let https = Url::parse("https://example.com").unwrap();
        let proxies = config(&settings);
        assert_eq!(
            proxies
                .for_url(&http)
                .unwrap()
                .unwrap()
                .endpoint
                .host_port(),
            "fallback:8000"
        );
        let secure = proxies.for_url(&https).unwrap().unwrap();
        assert_eq!(secure.endpoint.as_str(), "http://secure:3128/");
        assert_eq!(secure.authorization.as_ref().unwrap(), "Basic dXNlcjpwYXNz");
        let cgi = config(&[
            ("REQUEST_METHOD", "GET"),
            ("HTTP_PROXY", "host:8080"),
            ("ALL_PROXY", "other:8080"),
        ]);
        assert!(cgi.for_url(&http).unwrap().is_none());
        assert!(cgi.for_url(&https).unwrap().is_none());
    }

    #[test]
    fn invalid_selected_proxy_cannot_fall_back_or_connect_directly() {
        let proxies = config(&[
            ("HTTPS_PROXY", "http://[fe80::1%2]:8080"),
            ("ALL_PROXY", "other:8080"),
            ("NO_PROXY", "internal.test"),
        ]);
        let public = Url::parse("https://example.org/").unwrap();
        assert!(matches!(
            proxies.for_url(&public),
            Err("Invalid HTTP proxy URL")
        ));
        let excluded = Url::parse("https://internal.test/").unwrap();
        assert!(proxies.for_url(&excluded).unwrap().is_none());
        let http = Url::parse("http://example.org/").unwrap();
        assert_eq!(
            proxies
                .for_url(&http)
                .unwrap()
                .unwrap()
                .endpoint
                .host_port(),
            "other:8080"
        );
    }

    #[test]
    fn no_proxy_matches_domain_boundaries_and_same_family_networks() {
        let proxies = config(&[
            ("ALL_PROXY", "proxy:8080"),
            ("no_proxy", "*"),
            (
                "NO_PROXY",
                " .Example.COM, internal.test, 192.0.2.9, 10.0.0.1/8, 2001:db8::/32, ::1",
            ),
        ]);
        let bypass = |host| {
            proxies
                .for_url(&Url::parse(&format!("https://{host}/")).unwrap())
                .unwrap()
                .is_none()
        };
        for host in [
            "example.com",
            "cdn.example.com:444",
            "sub.internal.test",
            "192.0.2.9",
            "10.23.45.67",
            "[2001:db8::9]",
            "[::1]",
        ] {
            assert!(bypass(host), "{host}");
        }
        for host in [
            "notexample.com",
            "example.com.bad",
            "192.0.2.8",
            "11.0.0.1",
            "[2001:db9::9]",
        ] {
            assert!(!bypass(host), "{host}");
        }
        let wildcard = config(&[("https_proxy", "proxy:8080"), ("no_proxy", "*")]);
        assert!(
            wildcard
                .for_url(&Url::parse("https://example.net").unwrap())
                .unwrap()
                .is_none()
        );
        assert!(
            wildcard
                .for_url(&Url::parse("https://127.0.0.1").unwrap())
                .unwrap()
                .is_some()
        );
    }
}
