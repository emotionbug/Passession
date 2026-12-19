use std::borrow::Cow;

const HEX: &[u8; 16] = b"0123456789ABCDEF";
const ESCAPES: [[u8; 3]; 256] = {
    let mut table = [[b'%'; 3]; 256];
    let mut i = 0;
    while i < table.len() {
        table[i][1] = HEX[i >> 4];
        table[i][2] = HEX[i & 15];
        i += 1;
    }
    table
};

pub(crate) fn escape(byte: u8) -> &'static str {
    str::from_utf8(&ESCAPES[byte as usize]).unwrap()
}

// WHATWG percent-encode sets, in addition to non-ASCII and control bytes.
#[derive(Clone, Copy)]
pub(crate) enum Set {
    Opaque,
    Fragment,
    Query,
    SpecialQuery,
    Path,
    UserInfo,
    #[cfg(not(target_arch = "wasm32"))]
    FileSegment,
}

impl Set {
    fn contains(self, b: u8) -> bool {
        let common = matches!(b, b' ' | b'"' | b'<' | b'>');
        let query = common || b == b'#';
        let path = query || matches!(b, b'?' | b'^' | b'`' | b'{' | b'}');
        match self {
            Self::Opaque => false,
            Self::Fragment => common || b == b'`',
            Self::Query => query,
            Self::SpecialQuery => query || b == b'\'',
            Self::Path => path,
            Self::UserInfo => path || b"/:;=@[\\]|".contains(&b),
            #[cfg(not(target_arch = "wasm32"))]
            Self::FileSegment => path || matches!(b, b'/' | b'%' | b'\\'),
        }
    }
}

pub(crate) fn encode(out: &mut String, bytes: &[u8], set: Set) {
    for &b in bytes {
        if !(b' '..=b'~').contains(&b) || set.contains(b) {
            out.push_str(escape(b));
        } else {
            out.push(b as char);
        }
    }
}

pub(crate) fn decode(input: &str, plus_is_space: bool) -> Cow<'_, [u8]> {
    let bytes = input.as_bytes();
    let Some(mut i) = bytes
        .iter()
        .position(|&b| b == b'%' || (plus_is_space && b == b'+'))
    else {
        return Cow::Borrowed(bytes);
    };
    let mut decoded = Vec::with_capacity(bytes.len());
    decoded.extend_from_slice(&bytes[..i]);
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(&[a, b]) = bytes.get(i + 1..i + 3)
            && let (Some(hi), Some(lo)) = ((a as char).to_digit(16), (b as char).to_digit(16))
        {
            decoded.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            decoded.push(if plus_is_space && bytes[i] == b'+' {
                b' '
            } else {
                bytes[i]
            });
            i += 1;
        }
    }
    Cow::Owned(decoded)
}
