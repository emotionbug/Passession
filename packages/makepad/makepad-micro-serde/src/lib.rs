pub use makepad_micro_serde_derive::*;
 
mod serde_bin;
pub use crate::serde_bin::*;

// `first` is already consumed by the tokenizer. Only the ASCII digits
// and decimal point that follow it belong to this token.
fn scan_number(first: char, chars: &mut std::str::Chars<'_>, buf: &mut String) -> bool {
    let tail = chars.as_str();
    let mut decimal = false;
    let mut len = 0;
    for byte in tail.bytes() {
        match byte {
            b'0'..=b'9' => {}
            b'.' if !decimal => decimal = true,
            _ => break,
        }
        len += 1;
    }
    buf.clear();
    buf.reserve(1 + len);
    buf.push(first);
    buf.push_str(&tail[..len]);
    *chars = tail[len..].chars();
    decimal
}

mod serde_json;
pub use crate::serde_json::*;

mod serde_ron;
pub use crate::serde_ron::*;