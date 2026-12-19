//! This module contains code for tokenizing Rust code.
//! 
//! The tokenizer in this module supports lazy tokenization. That is, it has an explicit state,
//! which can be recorded at the start of each line. Running the tokenizer with the same starting
//! state on the same line will always result in the same sequence of tokens. This means that if
//! neither the contents nor the starting state of the tokenizer changed for a given line, that
//! line does not need to be retokenized. 
//! 
//! The tokenizer consumes one token at a time. The only exception to this are multiline tokens,
//! such as comments and strings, which are broken up into separate tokens for each line.
//! Consequently, the only time the tokenizer can end up in a state other than the initial state is
//! when it is in the middle of tokenizing a multiline token and runs into the end of the line
//! before it finds the end of the token.

use {
    std::sync::Arc,
    crate::{
        char_ext::CharExt,
        live_id::{LiveId, LiveIdBatch},
        full_token::{TokenWithLen, Delim, FullToken},
        colorhex
    },
};

/// The state of the tokenizer.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum State {
    Initial(InitialState),
    BlockCommentTail(BlockCommentTailState),
    DoubleQuotedStringTail(DoubleQuotedStringTailState),
    //DoubleQuotedDependencyTailState(DoubleQuotedDependencyTailState),
    RawDoubleQuotedStringTail(RawDoubleQuotedStringTailState),
}

impl Default for State {
    fn default() -> State {
        State::Initial(InitialState)
    }
}

impl State {
    /// Advances by one token, reporting its length in Unicode scalar values.
    /// Identifier names are published when this returns `None`. If stopping early, call
    /// [`Cursor::flush_identifiers`] before looking up names.
    /// 
    /// # Examples
    /// 
    /// ```
    /// use makepad_live_tokenizer::{
    ///     full_token::{FullToken, TokenWithLen},
    ///     tokenizer::{Cursor, InitialState, State}
    /// };
    /// 
    /// let state = State::default();
    /// let mut cursor = Cursor::new("123");
    /// assert_eq!(
    ///     state.next(&mut cursor),
    ///     (
    ///         State::Initial(InitialState),
    ///         Some(TokenWithLen {
    ///            len: 3,
    ///            token: FullToken::Int(123),
    ///         })
    ///     )
    /// );
    /// ```
    pub fn next(self, cursor: &mut Cursor) -> (State, Option<TokenWithLen>) {
        if cursor.peek(0) == '\0' {
            cursor.flush_identifiers();
            return (self, None);
        }
        let start = cursor.index;
        let (next_state, token) = match self {
            State::Initial(state) => state.next(cursor),
            State::BlockCommentTail(state) => state.next(cursor),
            State::DoubleQuotedStringTail(state) => state.next(cursor),
            State::RawDoubleQuotedStringTail(state) => state.next(cursor),
            //State::DoubleQuotedDependencyTailState(state)=> state.next(cursor)
        };
        let end = cursor.index;
        assert!(start < end);
        (
            next_state,
            Some(TokenWithLen {
                len: end - start,
                token,
            }),
        )
    }
}

/// The state of the tokenizer when it is not in the middle of any token.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct InitialState;

impl InitialState {
    fn next(self, cursor: &mut Cursor<'_>) -> (State, FullToken) {
        match (cursor.peek(0), cursor.peek(1), cursor.peek(2)) {
            ('r', '#', '"') | ('r', '#', '#') => self.raw_string(cursor),
            ('b', 'r', '"') | ('b', 'r', '#') => self.raw_byte_string(cursor),
            ('.', '.', '.') | ('.', '.', '=') | ('<', '<', '=') | ('>', '>', '=') => {
                (State::Initial(InitialState), cursor.punct(3))
            }
            ('/', '/', _) => self.line_comment(cursor),
            ('/', '*', _) => self.block_comment(cursor),
            //('b', '\'', _) => self.byte(cursor),
            ('b', '"', _) => self.byte_string(cursor),
            //('d', '"', _) => self.dependency_string(cursor),
            ('!', '=', _)
                | ('%', '=', _)
                | ('&', '&', _)
                | ('&', '=', _)
                | ('*', '=', _)
                | ('+', '=', _)
                | ('-', '=', _)
                | ('-', '>', _)
                | ('.', '.', _)
                | ('/', '=', _)
                | (':', ':', _)
                | ('<', '<', _)
                | ('<', '=', _)
                | ('=', '=', _)
                | ('=', '>', _)
                | ('>', '=', _)
                | ('>', '>', _)
                | ('^', '=', _)
                | ('|', '=', _)
                | ('|', '|', _) => {
                (State::Initial(InitialState), cursor.punct(2))
            }
            //('\'', _, _) => self.char_or_lifetime(cursor),
            ('"', _, _) => self.string(cursor),
            ('(', _, _) => {
                cursor.skip_ascii(1);
                (
                    State::Initial(InitialState),
                    FullToken::Open(Delim::Paren),
                )
            }
            (')', _, _) => {
                cursor.skip_ascii(1);
                (
                    State::Initial(InitialState),
                    FullToken::Close(Delim::Paren),
                )
            }
            ('[', _, _) => {
                cursor.skip_ascii(1);
                (
                    State::Initial(InitialState),
                    FullToken::Open(Delim::Bracket),
                )
            }
            (']', _, _) => {
                cursor.skip_ascii(1);
                (
                    State::Initial(InitialState),
                    FullToken::Close(Delim::Bracket),
                )
            }
            ('{', _, _) => {
                cursor.skip_ascii(1);
                (
                    State::Initial(InitialState),
                    FullToken::Open(Delim::Brace),
                )
            }
            ('}', _, _) => {
                cursor.skip_ascii(1);
                (
                    State::Initial(InitialState),
                    FullToken::Close(Delim::Brace),
                )
            }
            ('#', ch1, ch2) if ch1 == 'x' && ch2.is_ascii_hexdigit() || ch1.is_ascii_hexdigit() => self.color(cursor),
            ('.', ch1, _) if ch1.is_ascii_digit() => self.number(cursor),
            //('-', ch1, _) if ch1.is_ascii_digit() => self.number(cursor),
            //('-', '.', ch1) if ch1.is_ascii_digit() => self.number(cursor),
            ('!', _, _)
                | ('#', _, _)
                | ('$', _, _)
                | ('%', _, _)
                | ('&', _, _)
                | ('*', _, _)
                | ('+', _, _)
                | (',', _, _)
                | ('-', _, _)
                | ('.', _, _)
                | ('/', _, _)
                | (':', _, _)
                | (';', _, _)
                | ('<', _, _)
                | ('=', _, _)
                | ('>', _, _)
                | ('?', _, _)
                | ('@', _, _)
                | ('^', _, _)
               // | ('_', _, _)
                | ('|', _, _) => {
                (State::Initial(InitialState), cursor.punct(1))
            }
            (ch, _, _) if ch.is_identifier_start() => self.identifier_or_bool(cursor),
            (ch, _, _) if ch.is_ascii_digit() => self.number(cursor),
            (ch, _, _) if ch.is_whitespace() => self.whitespace(cursor),
            (ch, _, _) => {
                cursor.advance(ch);
                (State::Initial(InitialState), FullToken::Unknown)
            }
        }
    }
    
    fn line_comment(self, cursor: &mut Cursor) -> (State, FullToken) {
        debug_assert!(cursor.peek(0) == '/' && cursor.peek(1) == '/');
        cursor.skip_ascii(2);
        while cursor.skip_if( | ch | ch != '\n' && ch != '\0') {}
        (State::Initial(InitialState), FullToken::Comment)
    }
    
    fn block_comment(self, cursor: &mut Cursor<'_>) -> (State, FullToken) {
        debug_assert!(cursor.peek(0) == '/' && cursor.peek(1) == '*');
        cursor.skip_ascii(2);
        BlockCommentTailState {depth: 0}.next(cursor)
    }
    
    fn identifier_or_bool(self, cursor: &mut Cursor) -> (State, FullToken) {
        debug_assert!(cursor.peek(0).is_identifier_start());
        let start = cursor.byte;
        cursor.skip_identifier();
        let token = match &cursor.source[start..cursor.byte] {
            "true" => FullToken::Bool(true),
            "false" => FullToken::Bool(false),
            name => FullToken::Ident(cursor.identifiers.intern(name)),
        };
        (State::Initial(InitialState), token)
    }

    fn number(self, cursor: &mut Cursor) -> (State, FullToken) {
        match (cursor.peek(0), cursor.peek(1)) {
            ('0', 'b') => {
                cursor.skip_ascii(2);
                if !cursor.skip_digits(2) {
                    return (State::Initial(InitialState), FullToken::Unknown);
                }
                (State::Initial(InitialState), FullToken::OtherNumber)
            }
            ('0', 'o') => {
                cursor.skip_ascii(2);
                if !cursor.skip_digits(8) {
                    return (State::Initial(InitialState), FullToken::Unknown);
                }
                (State::Initial(InitialState), FullToken::OtherNumber)
            }
            ('0', 'x') => {
                cursor.skip_ascii(2);
                if !cursor.skip_digits(16) {
                    return (State::Initial(InitialState), FullToken::Unknown);
                }
                (State::Initial(InitialState), FullToken::OtherNumber)
            }
            _ => {
                let start = cursor.byte;
                cursor.skip_digits(10);
                
                match cursor.peek(0) {
                    '.' if cursor.peek(1) != '.' && !cursor.peek(0).is_identifier_start() => {
                        cursor.skip_ascii(1);
                        if cursor.skip_digits(10) && (cursor.peek(0) == 'E' || cursor.peek(0) == 'e') && !cursor.skip_exponent() {
                            return (State::Initial(InitialState), FullToken::Unknown);
                        }
                        if cursor.skip_suffix() {
                            return (State::Initial(InitialState), FullToken::OtherNumber)
                        }
                        // parse as float
                        if let Ok(value) = cursor.source[start..cursor.byte].parse::<f64>() {
                            (State::Initial(InitialState), FullToken::Float(value))
                        }
                        else {
                            (State::Initial(InitialState), FullToken::Unknown)
                        }
                    }
                    'E' | 'e' => {
                        if !cursor.skip_exponent() {
                            return (State::Initial(InitialState), FullToken::Unknown);
                        }
                        if cursor.skip_suffix() {
                            return (State::Initial(InitialState), FullToken::OtherNumber)
                        }
                        // parse as float
                        if let Ok(value) = cursor.source[start..cursor.byte].parse::<f64>() {
                            (State::Initial(InitialState), FullToken::Float(value))
                        }
                        else {
                            (State::Initial(InitialState), FullToken::Unknown)
                        }
                    }
                    _ => {
                        if cursor.skip_suffix() {
                            return (State::Initial(InitialState), FullToken::OtherNumber)
                        }
                        // normal number
                        if let Ok(value) = cursor.source[start..cursor.byte].parse::<i64>() {
                            (State::Initial(InitialState), FullToken::Int(value))
                        }
                        else {
                            (State::Initial(InitialState), FullToken::Unknown)
                        }
                    }
                }
            }
        }
    }
    
    fn color(self, cursor: &mut Cursor) -> (State, FullToken) {
        cursor.skip_ascii(if cursor.peek(1) == 'x' { 2 } else { 1 });
        let start = cursor.byte;
        if !cursor.skip_digits(16) {
            return (State::Initial(InitialState), FullToken::Unknown);
        }
        if let Ok(col) = colorhex::hex_bytes_to_u32(&cursor.source.as_bytes()[start..cursor.byte]) {
            (State::Initial(InitialState), FullToken::Color(col))
        }
        else {
            (State::Initial(InitialState), FullToken::Unknown)
        }
    }
    /*
    fn char_or_lifetime(self, cursor: &mut Cursor) -> (State, FullToken) {
        if cursor.peek(1).is_identifier_start() && cursor.peek(2) != '\'' {
            debug_assert!(cursor.peek(0) == '\'');
            cursor.skip(2);
            while cursor.skip_if( | ch | ch.is_identifier_continue()) {}
            if cursor.peek(0) == '\'' {
                cursor.skip(1);
                cursor.skip_suffix();
                (State::Initial(InitialState), FullToken::String)
            } else {
                (State::Initial(InitialState), FullToken::Lifetime)
            }
        } else {
            self.single_quoted_string(cursor)
        }
    }*/
    
    /*fn byte(self, cursor: &mut Cursor) -> (State, FullToken) {
        debug_assert!(cursor.peek(0) == 'b');
        cursor.skip(1);
        self.single_quoted_string(cursor)
    }*/
    
    fn string(self, cursor: &mut Cursor) -> (State, FullToken) {
        self.double_quoted_string(cursor)
    }

    /*fn dependency_string(self, cursor: &mut Cursor) -> (State, FullToken) {
        debug_assert!(cursor.peek(0) == 'd');
        cursor.skip(1);
        self.double_quoted_dependency(cursor)
    }
    */
    
    fn byte_string(self, cursor: &mut Cursor) -> (State, FullToken) {
        debug_assert!(cursor.peek(0) == 'b');
        cursor.skip_ascii(1);
        self.double_quoted_string(cursor)
    }
    
    fn raw_string(self, cursor: &mut Cursor) -> (State, FullToken) {
        debug_assert!(cursor.peek(0) == 'r');
        cursor.skip_ascii(1);
        self.raw_double_quoted_string(cursor)
    }
    
    fn raw_byte_string(self, cursor: &mut Cursor) -> (State, FullToken) {
        debug_assert!(cursor.peek(0) == 'b' && cursor.peek(1) == 'r');
        cursor.skip_ascii(2);
        self.raw_double_quoted_string(cursor)
    }
    /*
    fn single_quoted_string(self, cursor: &mut Cursor) -> (State, FullToken) {
        debug_assert!(cursor.peek(0) == '\'');
        cursor.skip(1);
        loop {
            match (cursor.peek(0), cursor.peek(1)) {
                ('\'', _) => {
                    cursor.skip(1);
                    cursor.skip_suffix();
                    break;
                }
                ('\0', _) => return (State::Initial(InitialState), FullToken::Unknown),
                ('\\', '\'') | ('\\', '\\') => cursor.skip(2),
                _ => cursor.skip(1),
            }
        }
        (State::Initial(InitialState), FullToken::String)
    }*/
    
    fn double_quoted_string(self, cursor: &mut Cursor) -> (State, FullToken) {
        debug_assert!(cursor.peek(0) == '"');
        cursor.skip_ascii(1);
        DoubleQuotedStringTailState.next(cursor)
    }
/*
    fn double_quoted_dependency(self, cursor: &mut Cursor) -> (State, FullToken) {
        debug_assert!(cursor.peek(0) == '"');
        cursor.skip(1);
        DoubleQuotedDependencyTailState.next(cursor)
    }*/
    
    fn raw_double_quoted_string(self, cursor: &mut Cursor) -> (State, FullToken) {
        let mut start_hash_count = 0;
        while cursor.skip_if( | ch | ch == '#') {
            start_hash_count += 1;
        }
        RawDoubleQuotedStringTailState {start_hash_count}.next(cursor)
    }
    
    fn whitespace(self, cursor: &mut Cursor) -> (State, FullToken) {
        debug_assert!(cursor.peek(0).is_whitespace());
        while cursor.skip_if(char::is_whitespace) {}
        (State::Initial(InitialState), FullToken::Whitespace)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BlockCommentTailState {
    depth: usize,
}

impl BlockCommentTailState {
    fn next(self, cursor: &mut Cursor<'_>) -> (State, FullToken) {
        let mut state = self;
        loop {
            match (cursor.peek(0), cursor.peek(1)) {
                ('/', '*') => {
                    cursor.skip_ascii(2);
                    state.depth += 1;
                }
                ('*', '/') => {
                    cursor.skip_ascii(2);
                    if state.depth == 0 {
                        break (State::Initial(InitialState), FullToken::Comment);
                    }
                    state.depth -= 1;
                }
                ('\0', _) => {
                    break (State::BlockCommentTail(state), FullToken::Comment);
                }
                (ch, _) => cursor.advance(ch),
            }
        }
    }
}

/// The state of the tokenizer when it is in the middle of a double quoted string.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DoubleQuotedStringTailState;
  
impl DoubleQuotedStringTailState {
    fn next(self, cursor: &mut Cursor<'_>) -> (State, FullToken) {
        let mut s = String::new();
        enum Skip{
            Scanning(bool, usize, usize),
            Found(usize)
        }
        let mut skip = Skip::Scanning(true, 0,0);
        loop {
            match (cursor.peek(0), cursor.peek(1)) {
                ('"', _) => {
                    cursor.skip_ascii(1);
                    cursor.skip_suffix();
                    break (State::Initial(InitialState), FullToken::String(Arc::new(s)));
                }
                ('\0', _) => {
                    break (
                        State::DoubleQuotedStringTail(DoubleQuotedStringTailState),
                        FullToken::String(Arc::new(s)),
                    );
                }
                ('\\', '\\') => {
                    if let Skip::Scanning(_,_,len) = skip{
                        skip = Skip::Found(len);
                    }
                    s.push('\\');
                    cursor.skip_ascii(2);
                },
                ('\\', '"') => {
                    if let Skip::Scanning(_,_,len) = skip{
                        skip = Skip::Found(len);
                    }
                    s.push('"');
                    cursor.skip_ascii(2);
                },
                ('\\', 'n') => {
                    if let Skip::Scanning(_,_,len) = skip{
                        skip = Skip::Found(len);
                    }
                    s.push('\n');
                    cursor.skip_ascii(2);
                },
                ('\n',_)=>{ // first newline sets indent strip
                    s.push('\n');
                    if let Skip::Scanning(first,_,len) = skip{
                        skip = Skip::Scanning(first, 0, len);
                    }
                    else if let Skip::Found(len) = skip{
                        skip = Skip::Scanning(false, 0, len);
                    }
                    cursor.advance('\n');
                }
                (' ', _)=>{
                    if let Skip::Scanning(first, count, len) = &mut skip{
                        if *first{
                            *len += 1;
                        }
                        else{
                            if *count>=*len{
                                skip = Skip::Found(*len);
                                s.push(' ');
                            }
                            else{
                                *count += 1;
                            }
                        }
                    }
                    else{
                        s.push(' ');
                    }
                    cursor.skip_ascii(1);
                }
                (x,_) => {
                    if let Skip::Scanning(_,_,len) = skip{
                        skip = Skip::Found(len);
                    }
                    s.push(x);
                    cursor.advance(x);
                }
            }
        }
    }
}
/*
/// The state of the tokenizer when it is in the middle of a double quoted string.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DoubleQuotedDependencyTailState;

impl DoubleQuotedDependencyTailState {
    fn next(self, cursor: &mut Cursor<'_>) -> (State, FullToken) {
        loop {
            match (cursor.peek(0), cursor.peek(1)) {
                ('"', _) => {
                    cursor.skip(1);
                    cursor.skip_suffix();
                    break (State::Initial(InitialState), FullToken::Dependency);
                }
                ('\0', _) => {
                    break (
                        State::DoubleQuotedDependencyTailState(DoubleQuotedDependencyTailState),
                        FullToken::Dependency,
                    );
                }
                ('\\', '"') => cursor.skip(2),
                _ => cursor.skip(1),
            }
        }
    }
}*/

/// The state of the tokenizer when it is in the middle of a raw double quoted string.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RawDoubleQuotedStringTailState {
    start_hash_count: usize,
}

impl RawDoubleQuotedStringTailState {
    fn next(self, cursor: &mut Cursor<'_>) -> (State, FullToken) {
        let mut s = String::new();
        loop {
            match cursor.peek(0) {
                '"' => {
                    cursor.skip_ascii(1);
                    let mut end_hash_count = 0;
                    while end_hash_count < self.start_hash_count && cursor.skip_if( | ch | ch == '#') {
                        end_hash_count += 1;
                    }
                    if end_hash_count == self.start_hash_count {
                        cursor.skip_suffix();
                        break (State::Initial(InitialState), FullToken::String(Arc::new(s)));
                    }
                }
                '\0' => {
                    break (State::RawDoubleQuotedStringTail(self), FullToken::String(Arc::new(s)));
                }
                x => {
                    s.push(x);
                    cursor.advance(x);
                }
            }
        }
    }
}

/// A UTF-8 cursor. Byte offsets are private; public indices and columns count characters.
#[derive(Debug)]
pub struct Cursor<'a> {
    source: &'a str,
    byte: usize,
    index: usize,
    line: u32,
    column: u32,
    identifiers: LiveIdBatch<'a>,
}

impl<'a> Cursor<'a> {
    pub fn new(source: &'a str) -> Self {
        Self::with_position(source, 0, 0)
    }

    pub fn with_position(source: &'a str, line: u32, column: u32) -> Self {
        Self {
            source,
            byte: 0,
            index: 0,
            line,
            column,
            identifiers: LiveIdBatch::default(),
        }
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn position(&self) -> (u32, u32) {
        (self.line, self.column)
    }

    pub fn flush_identifiers(&mut self) {
        self.identifiers.flush().expect("LiveId collision");
    }

    #[inline]
    fn peek(&self, offset: usize) -> char {
        let remaining = &self.source[self.byte..];
        let Some(prefix) = remaining.as_bytes().get(..=offset) else {
            return '\0';
        };
        if prefix.is_ascii() {
            prefix[offset] as char
        } else {
            remaining.chars().nth(offset).unwrap_or('\0')
        }
    }

    fn punct(&mut self, len: usize) -> FullToken {
        let start = self.byte;
        self.skip_ascii(len);
        FullToken::Punct(LiveId::from_str(&self.source[start..self.byte]))
    }

    // Only for fixed ASCII syntax and runs known not to include a newline.
    fn skip_ascii(&mut self, len: usize) {
        self.byte += len;
        self.index += len;
        self.column += len as u32;
    }

    fn advance(&mut self, ch: char) {
        self.byte += ch.len_utf8();
        self.index += 1;
        if ch == '\n' {
            self.line += 1;
            self.column = 0;
        } else {
            self.column += 1;
        }
    }

    fn skip_if<P>(&mut self, predicate: P) -> bool
    where
    P: FnOnce(char) -> bool,
    {
        let ch = self.peek(0);
        if predicate(ch) {
            self.advance(ch);
            true
        } else {
            false
        }
    }
    
    fn skip_exponent(&mut self) -> bool {
        debug_assert!(self.peek(0) == 'E' || self.peek(0) == 'e');
        self.skip_ascii(1);
        if self.peek(0) == '+' || self.peek(0) == '-' {
            self.skip_ascii(1);
        }
        self.skip_digits(10)
    }
    
    fn skip_digits(&mut self, radix: u32) -> bool {
        let mut has_skip_digits = false;
        loop {
            match self.peek(0) {
                '_' => {
                    self.skip_ascii(1);
                }
                ch if ch.is_digit(radix) => {
                    self.skip_ascii(1);
                    has_skip_digits = true;
                }
                _ => break,
            }
        }
        has_skip_digits
    }
    
    fn skip_identifier(&mut self) {
        // Live identifiers are ASCII. Stop before the first byte of a non-ASCII character.
        let len = self.source.as_bytes()[self.byte..]
            .iter()
            .take_while(|&&byte| (byte as char).is_identifier_continue())
            .count();
        self.skip_ascii(len);
    }

    fn skip_suffix(&mut self) -> bool {
        if !self.peek(0).is_identifier_start() {
            return false;
        }
        self.skip_identifier();
        true
    }
}


#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TokenPos {
    pub line: usize,
    pub index: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TokenRange {
    pub start: TokenPos,
    pub end: TokenPos
}

impl TokenRange{
    pub fn is_in_range(&self, pos:TokenPos)->bool{
        if self.start.line == self.end.line{
            pos.line == self.start.line && pos.index >= self.start.index && pos.index < self.end.index
        }
        else{
            pos.line == self.start.line && pos.index >= self.start.index ||
            pos.line > self.start.line && pos.line < self.end.line ||
            pos.line == self.end.line && pos.index < self.end.index
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_multiline_positions_count_source_characters() {
        let source = "한/*값\n한\u{10437}*/\u{2003}\"á\\n\n\u{10437}\"::42";
        let mut cursor = Cursor::with_position(source, 4, 7);
        let mut state = State::default();
        let expected = [
            (FullToken::Unknown, 1, (4, 8)),
            (FullToken::Comment, 8, (5, 4)),
            (FullToken::Whitespace, 1, (5, 5)),
            (FullToken::String(Arc::new("á\n\n\u{10437}".into())), 7, (6, 2)),
            (FullToken::Punct(LiveId::from_str("::")), 2, (6, 4)),
            (FullToken::Int(42), 2, (6, 6)),
        ];
        for (token, len, end) in expected {
            let (next, actual) = state.next(&mut cursor);
            assert_eq!(actual, Some(TokenWithLen { token, len }));
            assert_eq!(cursor.position(), end);
            state = next;
        }
        assert_eq!(cursor.index(), source.chars().count());
        assert_eq!(state.next(&mut cursor).1, None);
    }

    #[test]
    fn utf8_identifier_boundaries_and_interned_names() {
        let mut tokens = Vec::new();
        {
            let source = String::from("true true_field2 false false2 true_field2\u{2003}#xabc .125e1");
            let mut cursor = Cursor::new(&source);
            let mut state = State::default();
            while let (next, Some(full_token)) = state.next(&mut cursor) {
                state = next;
                if !full_token.is_whitespace() {
                    tokens.push(full_token.token);
                }
            }
        }
        let field = LiveId::from_str("true_field2");
        let other = LiveId::from_str("false2");
        assert_eq!(tokens, [
            FullToken::Bool(true),
            FullToken::Ident(field),
            FullToken::Bool(false),
            FullToken::Ident(other),
            FullToken::Ident(field),
            FullToken::Color(0xaabbccff),
            FullToken::Float(1.25),
        ]);
        field.as_string(|name| assert_eq!(name, Some("true_field2")));
        other.as_string(|name| assert_eq!(name, Some("false2")));
    }
}
