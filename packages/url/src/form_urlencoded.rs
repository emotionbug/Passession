//! UTF-8 application/x-www-form-urlencoded query components.
use std::borrow::Cow;

use crate::encoding::{decode, escape};

fn literal(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'*' | b'-' | b'.' | b'_')
}

pub fn byte_serialize(mut bytes: &[u8]) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        let (&b, rest) = bytes.split_first()?;
        if literal(b) {
            let n = rest.iter().position(|&b| !literal(b)).unwrap_or(rest.len()) + 1;
            let (text, rest) = bytes.split_at(n);
            bytes = rest;
            Some(str::from_utf8(text).unwrap())
        } else {
            bytes = rest;
            Some(if b == b' ' { "+" } else { escape(b) })
        }
    })
}

/// Append one pair to a query string without a leading `?`.
pub fn append_pair(query: &mut String, key: &str, value: &str) {
    if !query.is_empty() {
        query.push('&');
    }
    query.extend(byte_serialize(key.as_bytes()));
    query.push('=');
    query.extend(byte_serialize(value.as_bytes()));
}

pub(crate) fn component(text: &str) -> Cow<'_, str> {
    match decode(text, true) {
        Cow::Borrowed(_) => Cow::Borrowed(text),
        Cow::Owned(bytes) => Cow::Owned(String::from_utf8_lossy_owned(bytes)),
    }
}
