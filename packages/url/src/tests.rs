use super::{Host, Url, form_urlencoded};
use std::net::{Ipv4Addr, Ipv6Addr};

#[test]
fn credentials_and_fragment_are_not_part_of_request_targets_or_origins() {
    let url =
        Url::parse("HTTPS://us é:r:@%45XAMPLE.com:8443/a//b/../%2e/café []^{}?x=' a+#tag` \"")
            .unwrap();
    assert_eq!(
        url.as_str(),
        "https://us%20%C3%A9:r%3A@example.com:8443/a//caf%C3%A9%20[]%5E%7B%7D?x=%27%20a+#tag%60%20%22"
    );
    assert_eq!(url.username(), "us%20%C3%A9");
    assert_eq!(url.password(), Some("r%3A"));
    assert_eq!(url.host(), Some(Host::Domain("example.com")));
    assert_eq!(url.host_port(), "example.com:8443");
    assert_eq!(url.origin_ascii(), "https://example.com:8443");
    assert_eq!(
        url.path_and_query(),
        "/a//caf%C3%A9%20[]%5E%7B%7D?x=%27%20a+"
    );
    assert_eq!(url.fragment(), Some("tag%60%20%22"));
    assert_eq!(
        Url::parse("http://A@B@C").unwrap().as_str(),
        "http://A%40B@c/"
    );
    assert_eq!(Url::parse("https://:@C:").unwrap().as_str(), "https://c/");
}

#[test]
fn special_authorities_normalize_addresses_and_default_ports() {
    for (input, expected) in [
        ("ws://0177.0x1:80/a/%2e/b/%2E./c", "ws://127.0.0.1/a/c"),
        ("http://2130706433", "http://127.0.0.1/"),
        ("http://127%2e1.:000080/", "http://127.0.0.1/"),
        ("http://1.2.65535:90", "http://1.2.255.255:90/"),
        (
            "https://0xffffffff:443//abc",
            "https://255.255.255.255//abc",
        ),
        ("ftp://EXAMPLE:21", "ftp://example/"),
        ("https://[::ffff:192.0.2.1]/", "https://[::ffff:c000:201]/"),
        (" \tHTTP:\\EXA\nMPLE\\foo\\..\\x ", "http://example/x"),
    ] {
        assert_eq!(Url::parse(input).unwrap().as_str(), expected, "{input}");
    }
    let url = Url::parse("wss://[0:0:0:0:0:0:0:1]:443").unwrap();
    assert_eq!(url.host(), Some(Host::Ipv6(Ipv6Addr::LOCALHOST)));
    assert_eq!(url.host_str(), Some("[::1]"));
    assert_eq!(url.port(), None);
    assert_eq!(url.port_or_known_default(), Some(443));
    assert_eq!(
        Url::parse("http://0x7f.1").unwrap().host(),
        Some(Host::Ipv4(Ipv4Addr::LOCALHOST))
    );
}

// Canonical serializations and rejections generated with url 2.5.9.
#[test]
fn special_domains_normalize_and_encode_each_unicode_label() {
    for (input, expected) in [
        ("https://münich.example/", "https://xn--mnich-kva.example/"),
        ("https://MÜNICH.example/", "https://xn--mnich-kva.example/"),
        (
            "https://mu\u{0308}nich.example/",
            "https://xn--mnich-kva.example/",
        ),
        (
            "http://m%C3%BCnich.example",
            "http://xn--mnich-kva.example/",
        ),
        ("https://한국.kr", "https://xn--3e0b707e.kr/"),
        ("https://straße.de/", "https://xn--strae-oqa.de/"),
        ("https://βόλος.gr/", "https://xn--nxasmm1c.gr/"),
        ("https://ΒΌΛΟΣ.gr/", "https://xn--nxasmq6b.gr/"),
        ("https://aéßéä.test/", "https://xn--a-qfapsb.test/"),
        ("https://İ.example/", "https://xn--i-9bb.example/"),
        ("https://K.example/", "https://k.example/"),
        ("https://münich。example/", "https://xn--mnich-kva.example/"),
        (
            "file://münich.example/path",
            "file://xn--mnich-kva.example/path",
        ),
        (
            "https://WWW.例え.テスト.Example./",
            "https://www.xn--r8jz45g.xn--zckzah.example./",
        ),
        (
            "https://münich.example:8443/straße?q=β",
            "https://xn--mnich-kva.example:8443/stra%C3%9Fe?q=%CE%B2",
        ),
    ] {
        let url = Url::parse(input).unwrap();
        assert_eq!(url.as_str(), expected, "{input}");
        assert_eq!(url, Url::parse(expected).unwrap(), "{input}");
    }
    let long = format!("https://{}.net/", "ö".repeat(64));
    assert_eq!(
        Url::parse(&long).unwrap().as_str(),
        format!("https://xn--nd{}.net/", "a".repeat(64))
    );
}

#[test]
fn malformed_authorities_are_not_domains_or_loopback_aliases() {
    for input in [
        "http://",
        "https://user@",
        "tcp://:123",
        "https://user@:443",
        "http://x:+1",
        "http://x:65536",
        "http://[::1]x:90",
        "http://::1/",
        "http://[::1%25eth0]",
        "http://user%40example%2f.evil/",
        "https://a%23b",
        "https://bad%zz/",
        "https://x%00y/",
        "https://a b/",
        "https://é%2Fhost.example",
        "https://é%00.test/",
        "https://é%FF/",
        "https://xn--0.한국/",
        "https://é.1/",
        "tcp://münich.example",
        "http://127.0.0.256",
        "http://1.2.65536",
        "http://0x100000000",
        "http://09/",
        "http://1.2.3.4.5/",
        "http://1..1/",
        "http://host.1/",
        "http://256.1/",
        "https://a|b/",
        "file://host:90/path",
        "file://user@host/path",
        "relative/path",
        "9https://host",
    ] {
        assert!(Url::parse(input).is_err(), "{input}");
    }
}

#[test]
fn non_special_authorities_and_opaque_links() {
    let url = Url::parse("TCP://User@Host:6767?ssl=true").unwrap();
    assert_eq!(url.as_str(), "tcp://User@Host:6767?ssl=true");
    assert_eq!(url.path(), "");
    assert_eq!(url.host_port(), "Host:6767");
    assert_eq!(url.origin_ascii(), "null");
    assert_eq!(
        Url::parse("tcp://127.1").unwrap().host(),
        Some(Host::Domain("127.1"))
    );
    assert_eq!(
        Url::parse("psess://H/a/../x%2Fy").unwrap().as_str(),
        "psess://H/x%2Fy"
    );
    let mail = Url::parse("mailto:joe smith@foo.org?token=' a'#my frag").unwrap();
    assert_eq!(
        mail.as_str(),
        "mailto:joe smith@foo.org?token='%20a'#my%20frag"
    );
    assert!(mail.join("next").is_err());
    assert_eq!(mail.join("#anchor").unwrap().fragment(), Some("anchor"));
}

#[test]
fn redirects_resolve_relative_to_the_correct_authority_and_directory() {
    let base = Url::parse("https://example/a/b?old#x").unwrap();
    for (target, expected) in [
        ("", "https://example/a/b?old"),
        ("#", "https://example/a/b?old#"),
        ("?new='yes'#part", "https://example/a/b?new=%27yes%27#part"),
        ("%2e%2e/asset name", "https://example/asset%20name"),
        ("./../c/.", "https://example/c/"),
        ("/other?", "https://example/other?"),
        ("//[::1]:443", "https://[::1]/"),
        (r"\\other\x", "https://other/x"),
        ("https:foo", "https://example/a/foo"),
        ("http:foo", "http://foo/"),
    ] {
        assert_eq!(base.join(target).unwrap().as_str(), expected, "{target}");
    }
    assert!(base.join("//bad:65536/x").is_err());
}

#[test]
fn mutating_path_and_query_keeps_delimiters_and_encoded_octets_distinct() {
    let mut url = Url::parse("http://localhost:8080/a?old#frag").unwrap();
    url.set_path("dir/../x%2Fy?#");
    assert_eq!(url.as_str(), "http://localhost:8080/x%2Fy%3F%23?old#frag");
    url.set_query(Some("a=1#' b"));
    assert_eq!(url.path_and_query(), "/x%2Fy%3F%23?a=1%23%27%20b");
    url.set_query(Some(""));
    assert_eq!(url.query(), Some(""));
    url.set_query(None);
    url.set_path("");
    assert_eq!(url.as_str(), "http://localhost:8080/#frag");
    assert_eq!(url.query(), None);
    assert_eq!(url.fragment(), Some("frag"));
}

#[test]
fn query_filter_removes_all_encoded_credentials_and_preserves_pair_order() {
    let mut url =
        Url::parse("wss://h/?%70assword=p%2B+%C3%A9&&flag&b=a=b&password=two&b=%FF%zz#f").unwrap();
    assert_eq!(url.take_query_param("password").as_deref(), Some("p+ é"));
    assert_eq!(url.as_str(), "wss://h/?flag=&b=a%3Db&b=%EF%BF%BD%25zz#f");
    let mut url = Url::parse("ws://h/?password=").unwrap();
    assert_eq!(url.take_query_param("password").as_deref(), Some(""));
    assert_eq!(url.as_str(), "ws://h/");
    let mut query = String::new();
    form_urlencoded::append_pair(&mut query, "k 1", "a+b&~*=é");
    form_urlencoded::append_pair(&mut query, "k 2", "");
    assert_eq!(query, "k+1=a%2Bb%26%7E*%3D%C3%A9&k+2=");
}

#[test]
fn special_hosts_require_decodable_non_ascii_punycode() {
    for invalid in [
        "https://dev--project.xn--0.pt",
        "http://xn--/",
        "ftp://XN--basic-/",
        "file://xn--a_!/share",
        "wss://%78n--9999999999999999.example",
    ] {
        assert!(Url::parse(invalid).is_err(), "{invalid}");
    }
    let valid = Url::parse("https://XN--BCHER-KVA.xn--r8jz45g.xn--zckzah").unwrap();
    assert_eq!(
        valid.host_str(),
        Some("xn--bcher-kva.xn--r8jz45g.xn--zckzah")
    );
    assert_eq!(Url::parse("tcp://xn--0").unwrap().host_str(), Some("xn--0"));
}

#[test]
fn blob_origins_inherit_only_http_and_https() {
    for (input, expected) in [
        ("blob:https://EXAMPLE:443/id", "https://example"),
        ("blob:http://example:8000/id", "http://example:8000"),
        ("blob:ftp://example/id", "null"),
        ("blob:ws://example/id", "null"),
        ("blob:wss://example/id", "null"),
    ] {
        assert_eq!(
            Url::parse(input).unwrap().origin_ascii(),
            expected,
            "{input}"
        );
    }
}

#[test]
fn empty_file_authority_does_not_hide_a_drive_from_dot_segments() {
    for input in ["file:///C:/../x", "file:///C|/dir/%2e%2e/../x"] {
        assert_eq!(Url::parse(input).unwrap().as_str(), "file:///C:/x");
    }
}

#[test]
fn bare_file_drive_is_a_root_for_absolute_and_relative_joins() {
    let disk = Url::parse("file:///C:").unwrap();
    for reference in ["/x", "x"] {
        assert_eq!(disk.join(reference).unwrap().as_str(), "file:///C:/x");
    }
}

#[test]
fn file_urls_handle_localhost_and_drive_roots() {
    let local = Url::parse("file://LOCALHOST//tmp/a/../b").unwrap();
    assert_eq!(local.as_str(), "file:///tmp/b");
    assert_eq!(local.host_str(), None);
    let disk = Url::parse("file://C|/dir/file").unwrap();
    assert_eq!(disk.as_str(), "file:///C:/dir/file");
    assert_eq!(disk.join("../../x").unwrap().as_str(), "file:///C:/x");
    assert_eq!(disk.join("/y").unwrap().as_str(), "file:///C:/y");
}

#[cfg(unix)]
#[test]
fn unix_paths_round_trip_reserved_and_non_utf8_bytes() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    let path = Path::new(OsStr::from_bytes(b"/tmp/100% #?\\/\xff"));
    let url = Url::from_file_path(path).unwrap();
    assert_eq!(url.as_str(), "file:///tmp/100%25%20%23%3F%5C/%FF");
    assert_eq!(
        Url::parse(url.as_str()).unwrap().to_file_path().unwrap(),
        path
    );
    assert!(Url::from_file_path("relative").is_err());
    assert!(
        Url::parse("file://remote/tmp/a")
            .unwrap()
            .to_file_path()
            .is_err()
    );
}

#[cfg(windows)]
#[test]
fn web_hosts_do_not_become_unc_shares() {
    assert!(
        Url::parse("https://example.com/share")
            .unwrap()
            .to_file_path()
            .is_err()
    );
}

#[cfg(windows)]
#[test]
fn windows_paths_distinguish_drives_and_network_shares() {
    for (path, raw) in [
        (r"C:\a b\x#", "file:///C:/a%20b/x%23"),
        (r"\\server\share\file%", "file://server/share/file%25"),
    ] {
        let url = Url::from_file_path(path).unwrap();
        assert_eq!(url.as_str(), raw);
        assert_eq!(url.to_file_path().unwrap(), std::path::Path::new(path));
    }
}
