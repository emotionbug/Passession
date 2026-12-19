use std::fmt::Write;
use std::net::{Ipv4Addr, Ipv6Addr};
use unicode_normalization::UnicodeNormalization;

use crate::encoding::{Set, decode, encode};
use crate::{Host, ParseError, Url, default_port};

impl Url {
    pub(crate) fn push_authority(&mut self, authority: &str) -> Result<(), ParseError> {
        let file = self.scheme() == "file";
        let special = self.special();
        self.text.push_str("//");
        self.host_start = self.text.len();
        self.host_end = self.host_start;
        if authority.is_empty() && (file || !special) {
            return Ok(());
        }
        let address = if let Some((info, address)) = authority.rsplit_once('@') {
            if file {
                return Err(ParseError::InvalidDomainCharacter);
            }
            let (name, password) = info.split_once(':').unwrap_or((info, ""));
            encode(&mut self.text, name.as_bytes(), Set::UserInfo);
            if !password.is_empty() {
                self.text.push(':');
                encode(&mut self.text, password.as_bytes(), Set::UserInfo);
            }
            if !name.is_empty() || !password.is_empty() {
                self.text.push('@');
            }
            self.host_start = self.text.len();
            address
        } else {
            authority
        };
        let (host, port) = split_address(address)?;
        if host.is_empty() {
            return Err(ParseError::EmptyHost);
        }
        self.host = push_host(&mut self.text, host, special, file)?;
        self.host_end = self.text.len();
        if let Some(raw) = port {
            if file || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ParseError::InvalidPort);
            }
            if !raw.is_empty() {
                let port = raw.parse::<u16>().map_err(|_| ParseError::InvalidPort)?;
                if default_port(self.scheme()) != Some(port) {
                    self.port = Some(port);
                    write!(self.text, ":{port}").unwrap();
                }
            }
        }
        Ok(())
    }
}

fn split_address(address: &str) -> Result<(&str, Option<&str>), ParseError> {
    if address.starts_with('[') {
        let end = address.find(']').ok_or(ParseError::InvalidIpv6Address)? + 1;
        let (host, rest) = address.split_at(end);
        if rest.is_empty() {
            Ok((host, None))
        } else {
            Ok((
                host,
                Some(
                    rest.strip_prefix(':')
                        .ok_or(ParseError::InvalidIpv6Address)?,
                ),
            ))
        }
    } else {
        Ok(match address.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (address, None),
        })
    }
}

fn push_host(
    out: &mut String,
    host: &str,
    special: bool,
    file: bool,
) -> Result<Option<Host<()>>, ParseError> {
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        let ip = inner
            .parse::<Ipv6Addr>()
            .map_err(|_| ParseError::InvalidIpv6Address)?;
        if ip.to_ipv4_mapped().is_some() {
            // URL IPv6 serialization never uses a dotted-decimal suffix.
            let parts = ip.segments();
            write!(out, "[::ffff:{:x}:{:x}]", parts[6], parts[7]).unwrap();
        } else {
            write!(out, "[{ip}]").unwrap();
        }
        return Ok(Some(Host::Ipv6(ip)));
    }
    let start = out.len();
    let domain = if special {
        let decoded = decode(host, false);
        let domain = str::from_utf8(&decoded).map_err(|_| ParseError::InvalidDomainCharacter)?;
        push_domain(out, domain)?;
        &out[start..]
    } else {
        host
    };
    if (!special && !domain.is_ascii())
        || domain.bytes().any(|b| {
            b"\0\t\n\r #/:<>?@[\\]^|".contains(&b)
                || (special && (b.is_ascii_control() || b == b'%'))
        })
    {
        return Err(ParseError::InvalidDomainCharacter);
    }
    if !special {
        encode(out, host.as_bytes(), Set::Opaque);
    } else if file && domain == "localhost" {
        out.truncate(start);
        return Ok(None);
    } else if let Some(ip) = ipv4(domain)? {
        out.truncate(start);
        write!(out, "{ip}").unwrap();
        return Ok(Some(Host::Ipv4(ip)));
    } else {
        for label in domain.split('.') {
            if let Some(payload) = label.strip_prefix("xn--") {
                validate_punycode(payload)?;
            }
        }
    }
    Ok(Some(Host::Domain(())))
}

fn push_domain(out: &mut String, domain: &str) -> Result<(), ParseError> {
    if domain.is_ascii() {
        let start = out.len();
        out.push_str(domain);
        out[start..].make_ascii_lowercase();
        return Ok(());
    }

    // Nontransitional mapping preserves ß and final sigma. Unlike url 2.x
    // we don't implement the full UTS #46 mapping/disallowed tables, bidi
    // or ContextJ checks. Neither parser enforces DNS length limits.
    let mut mapped = Vec::new();
    for (i, label) in domain.split(['.', '。', '．', '｡']).enumerate() {
        if i != 0 {
            out.push('.');
        }
        if label.is_ascii() {
            let start = out.len();
            out.push_str(label);
            out[start..].make_ascii_lowercase();
        } else {
            mapped.clear();
            mapped.extend(label.nfc().flat_map(char::to_lowercase).nfc());
            if mapped.iter().all(char::is_ascii) {
                out.extend(&mapped);
            } else {
                push_punycode(out, &mapped)?;
            }
        }
    }
    Ok(())
}

// RFC 3492 section 6.3. Copy the basic characters first, then encode
// insertions in increasing code point order using the decoder's bias rule.
fn push_punycode(out: &mut String, label: &[char]) -> Result<(), ParseError> {
    const INVALID: ParseError = ParseError::InvalidDomainCharacter;
    let len = u32::try_from(label.len()).map_err(|_| INVALID)?;
    out.push_str("xn--");
    let start = out.len();
    out.extend(label.iter().filter(|c| c.is_ascii()));
    let basic = (out.len() - start) as u32;
    if basic != 0 {
        out.push('-');
    }

    let mut handled = basic;
    let mut n = 128;
    let mut bias = 72;
    let mut delta = 0u32;
    while handled < len {
        let next = label
            .iter()
            .map(|&c| c as u32)
            .filter(|&c| c >= n)
            .min()
            .unwrap();
        let skip = (next - n).checked_mul(handled + 1).ok_or(INVALID)?;
        delta = delta.checked_add(skip).ok_or(INVALID)?;
        n = next;
        for &ch in label {
            let code = ch as u32;
            if code < n {
                delta = delta.checked_add(1).ok_or(INVALID)?;
            } else if code == n {
                push_delta(out, delta, bias);
                bias = adapt_bias(delta, handled + 1, handled == basic);
                delta = 0;
                handled += 1;
            }
        }
        delta = delta.checked_add(1).ok_or(INVALID)?;
        n += 1;
    }
    Ok(())
}

fn push_delta(out: &mut String, mut value: u32, bias: u32) {
    const DIGITS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut k = 36u32;
    loop {
        let threshold = k.saturating_sub(bias).clamp(1, 26);
        if value < threshold {
            out.push(DIGITS[value as usize] as char);
            return;
        }
        value -= threshold;
        let digit = threshold + value % (36 - threshold);
        out.push(DIGITS[digit as usize] as char);
        value /= 36 - threshold;
        k += 36;
    }
}

// RFC 3492 section 6.2. Validation needs the count and insertion index, not
// the decoded string. This checks Punycode syntax, not UTS #46 mapping.
fn validate_punycode(payload: &str) -> Result<(), ParseError> {
    const INVALID: ParseError = ParseError::InvalidDomainCharacter;
    let (basic, encoded) = payload.rsplit_once('-').unwrap_or(("", payload));
    if encoded.is_empty() || (basic.is_empty() && payload.starts_with('-')) {
        return Err(INVALID);
    }
    let mut count = u32::try_from(basic.len()).map_err(|_| INVALID)?;
    let mut digits = encoded.bytes();
    let mut n = 128u32;
    let mut index = 0u32;
    let mut bias = 72;
    while digits.len() != 0 {
        let old_index = index;
        let mut weight = 1u32;
        let mut k = 36u32;
        loop {
            let digit = match digits.next() {
                Some(b @ b'a'..=b'z') => u32::from(b - b'a'),
                Some(b @ b'0'..=b'9') => u32::from(b - b'0') + 26,
                _ => return Err(INVALID),
            };
            index = index
                .checked_add(digit.checked_mul(weight).ok_or(INVALID)?)
                .ok_or(INVALID)?;
            let threshold = k.saturating_sub(bias).clamp(1, 26);
            if digit < threshold {
                break;
            }
            weight = weight.checked_mul(36 - threshold).ok_or(INVALID)?;
            k += 36;
        }
        count = count.checked_add(1).ok_or(INVALID)?;
        bias = adapt_bias(index - old_index, count, old_index == 0);
        n = n.checked_add(index / count).ok_or(INVALID)?;
        char::from_u32(n).ok_or(INVALID)?;
        index = index % count + 1;
    }
    Ok(())
}

// RFC 3492 section 6.1, with the Punycode parameters from section 5.
fn adapt_bias(delta: u32, count: u32, first: bool) -> u32 {
    let mut delta = delta / if first { 700 } else { 2 };
    delta += delta / count;
    let mut k = 0;
    while delta > 455 {
        delta /= 35;
        k += 36;
    }
    k + 36 * delta / (delta + 38)
}

// A numeric final label commits a special host to IPv4 parsing. Earlier
// components take one byte each; the last fills all the remaining bytes.
fn ipv4(domain: &str) -> Result<Option<Ipv4Addr>, ParseError> {
    let input = domain.strip_suffix('.').unwrap_or(domain);
    let last = input.rsplit('.').next().unwrap();
    if last.is_empty()
        || !(last.bytes().all(|b| b.is_ascii_digit())
            || hex_digits(last).is_some_and(|s| s.bytes().all(|b| b.is_ascii_hexdigit())))
    {
        return Ok(None);
    }
    let mut parts = input.split('.').peekable();
    let mut addr = 0u32;
    let mut used = 0;
    while let Some(part) = parts.next() {
        let (digits, radix) = if let Some(hex) = hex_digits(part) {
            (if hex.is_empty() { "0" } else { hex }, 16)
        } else if part.starts_with('0') && part.len() > 1 {
            (&part[1..], 8)
        } else {
            (part, 10)
        };
        if digits.starts_with('+') {
            return Err(ParseError::InvalidIpv4Address);
        }
        let n = u32::from_str_radix(digits, radix).map_err(|_| ParseError::InvalidIpv4Address)?;
        if parts.peek().is_none() {
            if n > u32::MAX >> used {
                return Err(ParseError::InvalidIpv4Address);
            }
            addr |= n;
        } else {
            if used == 24 || n > 255 {
                return Err(ParseError::InvalidIpv4Address);
            }
            used += 8;
            addr |= n << (32 - used);
        }
    }
    Ok(Some(Ipv4Addr::from(addr)))
}

fn hex_digits(s: &str) -> Option<&str> {
    s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))
}
