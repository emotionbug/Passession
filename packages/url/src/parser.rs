use std::borrow::Cow;

use crate::encoding::{Set, encode};
use crate::{ParseError, Url};

fn clean(input: &str) -> Cow<'_, str> {
    if input.contains(['\t', '\r', '\n']) {
        Cow::Owned(input.replace(['\t', '\r', '\n'], ""))
    } else {
        Cow::Borrowed(input)
    }
}

fn split_scheme(input: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = input.split_once(':')?;
    let mut bytes = scheme.bytes();
    (bytes.next()?.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')))
    .then_some((scheme, rest))
}

fn split_suffix(input: &str, delimiter: char) -> (&str, Option<&str>) {
    match input.split_once(delimiter) {
        Some((head, tail)) => (head, Some(tail)),
        None => (input, None),
    }
}

fn slash(c: char) -> bool {
    matches!(c, '/' | '\\')
}

fn double_slash(s: &str) -> bool {
    matches!(s.as_bytes(), [b'/' | b'\\', b'/' | b'\\', ..])
}

fn drive(s: &str) -> bool {
    matches!(s.as_bytes(), [letter, b':' | b'|'] if letter.is_ascii_alphabetic())
}

pub(crate) fn parse(input: &str, base: Option<&Url>) -> Result<Url, ParseError> {
    let input = clean(input.trim_matches(|c| c <= ' '));
    let (head, fragment) = split_suffix(&input, '#');
    let (head, query) = split_suffix(head, '?');
    let rest = match split_scheme(head) {
        Some((scheme, rest))
            if base.is_some_and(|base| {
                base.special()
                    && base.scheme().eq_ignore_ascii_case(scheme)
                    && (base.scheme() == "file" || !double_slash(rest))
            }) =>
        {
            rest
        }
        Some((scheme, rest)) => {
            let mut url = Url::absolute(scheme, rest)?;
            url.push_suffix(query, fragment);
            return Ok(url);
        }
        None => head,
    };
    let base = base.ok_or(ParseError::RelativeUrlWithoutBase)?;
    if base.opaque() && !input.starts_with('#') {
        return Err(ParseError::RelativeUrlWithCannotBeABaseBase);
    }
    if rest.is_empty() {
        let mut url = base.prefix(base.query_start);
        url.push_suffix(query.or_else(|| base.query()), fragment);
        return Ok(url);
    }
    let mut url = if base.scheme() == "file" {
        Url::file(rest, Some(base))?
    } else if double_slash(rest) {
        let mut url = Url::new(base.scheme(), rest.len());
        url.authority_path(
            rest.strip_prefix("//")
                .unwrap_or_else(|| rest.trim_start_matches(slash)),
        )?;
        url
    } else {
        let mut url = base.prefix(base.path_start);
        if url.host_start == url.scheme_end + 1 {
            url.path_start = url.host_start;
            url.text.truncate(url.path_start);
        }
        let directory = if rest.starts_with(slash) {
            ""
        } else {
            base.directory()
        };
        url.push_path(directory, rest.strip_prefix(slash).unwrap_or(rest));
        url.escape_authority();
        url
    };
    url.push_suffix(query, fragment);
    Ok(url)
}

impl Url {
    pub(crate) fn new(scheme: &str, length: usize) -> Self {
        let mut text = String::with_capacity(scheme.len() + length + 4);
        text.push_str(scheme);
        text.make_ascii_lowercase();
        text.push(':');
        Self {
            text,
            scheme_end: scheme.len(),
            host_start: scheme.len() + 1,
            host_end: scheme.len() + 1,
            host: None,
            port: None,
            path_start: scheme.len() + 1,
            query_start: 0,
            fragment_start: 0,
        }
    }

    fn prefix(&self, end: usize) -> Self {
        Self {
            text: self.text[..end].to_owned(),
            ..*self
        }
    }

    fn opaque(&self) -> bool {
        !self.text[self.scheme_end + 1..].starts_with('/')
    }

    fn absolute(scheme: &str, rest: &str) -> Result<Self, ParseError> {
        if scheme.eq_ignore_ascii_case("file") {
            return Self::file(rest, None);
        }
        let mut url = Self::new(scheme, rest.len());
        if url.special() {
            url.authority_path(rest.trim_start_matches(slash))?;
        } else if let Some(rest) = rest.strip_prefix("//") {
            url.authority_path(rest)?;
        } else if let Some(path) = rest.strip_prefix('/') {
            url.push_path("", path);
            url.escape_authority();
        } else {
            encode(&mut url.text, rest.as_bytes(), Set::Opaque);
        }
        Ok(url)
    }

    fn authority_path(&mut self, rest: &str) -> Result<(), ParseError> {
        let special = self.special();
        let end = rest
            .find(|c| c == '/' || (special && c == '\\'))
            .unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        self.push_authority(authority)?;
        self.path_start = self.text.len();
        if special || !path.is_empty() {
            self.push_path("", path.strip_prefix(slash).unwrap_or(path));
        }
        Ok(())
    }

    fn file(rest: &str, base: Option<&Self>) -> Result<Self, ParseError> {
        let mut directory = "";
        let mut path = rest.strip_prefix(slash).unwrap_or(rest);
        let mut authority = "";
        let mut inherit_host = false;
        if double_slash(rest) {
            path = &rest[2..];
            let first = path.split(slash).next().unwrap();
            if !drive(first) {
                authority = first;
                path = path[first.len()..].strip_prefix(slash).unwrap_or("");
            }
        } else if let Some(base) = base
            && !drive(path.split(slash).next().unwrap())
        {
            let root = base.path().split('/').nth(1).unwrap_or_default();
            if drive(root) && (rest.starts_with(slash) || base.path().len() == 3) {
                directory = &base.path()[..3];
            } else {
                inherit_host = true;
                if !rest.starts_with(slash) {
                    directory = base.directory();
                }
            }
        }
        let mut url = if let Some(base) = base.filter(|_| inherit_host) {
            base.prefix(base.path_start)
        } else {
            let mut url = Self::new("file", rest.len());
            url.push_authority(authority)?;
            url.path_start = url.text.len();
            url
        };
        if drive(path.split(slash).next().unwrap()) {
            url.text.push('/');
            url.text.push_str(&path[..1]);
            url.text.push(':');
            if path.len() == 2 {
                return Ok(url);
            }
            path = &path[3..];
        }
        url.push_path(directory, path);
        Ok(url)
    }

    fn directory(&self) -> &str {
        let path = self.path();
        &path[..path.rfind('/').map_or(0, |i| i + 1)]
    }

    // `directory` is an already serialized base directory or drive; `path`
    // is the unescaped remainder after consuming any leading separator.
    fn push_path(&mut self, directory: &str, path: &str) {
        let special = self.special();
        let file = self.scheme() == "file";
        self.text.push_str(directory);
        if !directory.ends_with('/') {
            self.text.push('/');
        }
        let mut parts = path
            .split(|c| c == '/' || (special && c == '\\'))
            .peekable();
        while let Some(part) = parts.next() {
            if part == "." || part.eq_ignore_ascii_case("%2e") {
                continue;
            }
            if part == ".."
                || part.eq_ignore_ascii_case(".%2e")
                || part.eq_ignore_ascii_case("%2e.")
                || part.eq_ignore_ascii_case("%2e%2e")
            {
                let current = &self.text[self.path_start..self.text.len() - 1];
                if !current.is_empty() && !(file && drive(&current[1..])) {
                    let last = current.rfind('/').unwrap();
                    self.text.truncate(self.path_start + last + 1);
                }
                continue;
            }
            encode(&mut self.text, part.as_bytes(), Set::Path);
            if parts.peek().is_some() {
                self.text.push('/');
            }
        }
        if file {
            let path = &self.text[self.path_start..];
            let slashes = path.len() - path.trim_start_matches('/').len();
            if slashes > 1 {
                self.text
                    .drain(self.path_start..self.path_start + slashes - 1);
            }
        }
    }

    fn escape_authority(&mut self) {
        if self.path_start == self.scheme_end + 1 && self.text[self.path_start..].starts_with("//")
        {
            // Keep a hostless path distinct from a network authority.
            self.text.insert_str(self.path_start, "/.");
            self.path_start += 2;
        }
    }

    pub(crate) fn push_suffix(&mut self, query: Option<&str>, fragment: Option<&str>) {
        self.query_start = self.text.len();
        if let Some(query) = query {
            let set = if self.special() {
                Set::SpecialQuery
            } else {
                Set::Query
            };
            self.text.push('?');
            encode(&mut self.text, query.as_bytes(), set);
        }
        self.fragment_start = self.text.len();
        if let Some(fragment) = fragment {
            self.text.push('#');
            encode(&mut self.text, fragment.as_bytes(), Set::Fragment);
        }
    }

    pub fn set_query(&mut self, query: Option<&str>) {
        let fragment = self.text.split_off(self.fragment_start);
        self.text.truncate(self.query_start);
        if query.is_none() && fragment.is_empty() && self.opaque() {
            self.text.truncate(self.text.trim_end_matches(' ').len());
        }
        self.push_suffix(query.map(clean).as_deref(), None);
        self.text.push_str(&fragment);
    }

    pub fn set_path(&mut self, path: &str) {
        let path = clean(path);
        let suffix = self.text.split_off(self.query_start);
        let opaque = self.opaque();
        self.text.truncate(self.path_start);
        if opaque {
            let path = if let Some(rest) = path.strip_prefix('/') {
                self.text.push_str("%2F");
                rest
            } else {
                &path
            };
            encode(&mut self.text, path.as_bytes(), Set::Opaque);
        } else if self.special() || !(path.is_empty() || path.starts_with(['?', '#'])) {
            let special = self.special();
            let path = path
                .strip_prefix(|c| c == '/' || (special && c == '\\'))
                .unwrap_or(&path);
            self.push_path("", path);
        }
        self.fragment_start = self.text.len() + (self.fragment_start - self.query_start);
        self.query_start = self.text.len();
        self.text.push_str(&suffix);
    }
}
