//! Relocatable output of `live_design!`. The host and target use this same
//! compiler. Only type IDs, file IDs and the location of the macro are bound
//! in the app. Edited source still goes through the same lexer and parser.
use crate::{
    live_parser::LiveParser,
    makepad_live_id::LiveIdInterner,
    makepad_math::{Vec2, Vec3, Vec4},
    makepad_micro_serde::{DeBin, DeBinErr, SerBin},
    LiveBinOp, LiveError, LiveFileId, LiveFont, LiveId, LiveImport, LiveModuleId, LiveNode,
    LiveNodeOrigin, LiveOriginal, LiveRegistry, LiveToken, LiveType, LiveUnOp, LiveValue, TextPos,
    TextSpan, TokenWithSpan,
};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

// Store only syntax here, never a process pointer, TypeId or expanded scope.
// String operands are token indices so nodes still share their token's Arc.
#[derive(SerBin, DeBin)]
enum Value {
    None,
    String(u32),
    Dependency(u32),
    Font(Vec<u32>, f32, f32),
    Bool(bool),
    Int64(i64),
    Float64(f64),
    Color(u32),
    Vec2(Vec2),
    Vec3(Vec3),
    Vec4(Vec4),
    Id(LiveId),
    IdPath(Arc<Vec<LiveId>>),
    ExprBinOp(LiveBinOp),
    ExprUnOp(LiveUnOp),
    ExprMember(LiveId),
    ExprCall(LiveId, usize),
    BareEnum(LiveId),
    Array,
    Expr,
    TupleEnum(LiveId),
    NamedEnum(LiveId),
    Object,
    Clone(LiveId),
    Close,
    Dsl(u32, u32),
    Import(LiveId, LiveId, LiveId),
}

impl Value {
    fn pack(value: LiveValue, strings: &HashMap<&str, u32>) -> Self {
        use LiveValue as L;
        match value {
            L::None => Self::None,
            L::String(s) => Self::String(strings[s.as_str()]),
            L::Dependency(s) => Self::Dependency(strings[s.as_str()]),
            L::Font(f) => Self::Font(
                f.paths.iter().map(|path| strings[path.as_str()]).collect(),
                f.ascender_fudge,
                f.descender_fudge,
            ),
            L::Bool(v) => Self::Bool(v),
            L::Int64(v) => Self::Int64(v),
            L::Float64(v) => Self::Float64(v),
            L::Color(v) => Self::Color(v),
            L::Vec2(v) => Self::Vec2(v),
            L::Vec3(v) => Self::Vec3(v),
            L::Vec4(v) => Self::Vec4(v),
            L::Id(v) => Self::Id(v),
            L::IdPath(v) => Self::IdPath(v),
            L::ExprBinOp(v) => Self::ExprBinOp(v),
            L::ExprUnOp(v) => Self::ExprUnOp(v),
            L::ExprMember(v) => Self::ExprMember(v),
            L::ExprCall { ident, args } => Self::ExprCall(ident, args),
            L::BareEnum(v) => Self::BareEnum(v),
            L::Array => Self::Array,
            L::Expr => Self::Expr,
            L::TupleEnum(v) => Self::TupleEnum(v),
            L::NamedEnum(v) => Self::NamedEnum(v),
            L::Object => Self::Object,
            L::Clone { clone } => Self::Clone(clone),
            L::Close => Self::Close,
            L::DSL {
                token_start,
                token_count,
                ..
            } => Self::Dsl(token_start, token_count),
            L::Import(i) => Self::Import(i.module_id.0, i.module_id.1, i.import_id),
            L::Root(_)
            | L::Class { .. }
            | L::Deref { .. }
            | L::Str(_)
            | L::InlineString(_)
            | L::Uint64(_)
            | L::Float32(_) => unreachable!("not a parser value"),
        }
    }

    fn unpack(self, tokens: &[TokenWithSpan]) -> LiveValue {
        use LiveValue as L;
        let string = |index: u32| match &tokens[index as usize].token {
            LiveToken::String(s) => s.clone(),
            _ => unreachable!("invalid string operand"),
        };
        match self {
            Self::None => L::None,
            Self::String(i) => L::String(string(i)),
            Self::Dependency(i) => L::Dependency(string(i)),
            Self::Font(paths, ascender_fudge, descender_fudge) => L::Font(LiveFont {
                paths: Arc::new(paths.into_iter().map(string).collect()),
                ascender_fudge,
                descender_fudge,
            }),
            Self::Bool(v) => L::Bool(v),
            Self::Int64(v) => L::Int64(v),
            Self::Float64(v) => L::Float64(v),
            Self::Color(v) => L::Color(v),
            Self::Vec2(v) => L::Vec2(v),
            Self::Vec3(v) => L::Vec3(v),
            Self::Vec4(v) => L::Vec4(v),
            Self::Id(v) => L::Id(v),
            Self::IdPath(v) => L::IdPath(v),
            Self::ExprBinOp(v) => L::ExprBinOp(v),
            Self::ExprUnOp(v) => L::ExprUnOp(v),
            Self::ExprMember(v) => L::ExprMember(v),
            Self::ExprCall(ident, args) => L::ExprCall { ident, args },
            Self::BareEnum(v) => L::BareEnum(v),
            Self::Array => L::Array,
            Self::Expr => L::Expr,
            Self::TupleEnum(v) => L::TupleEnum(v),
            Self::NamedEnum(v) => L::NamedEnum(v),
            Self::Object => L::Object,
            Self::Clone(clone) => L::Clone { clone },
            Self::Close => L::Close,
            Self::Dsl(token_start, token_count) => L::DSL {
                token_start,
                token_count,
                expand_index: None,
            },
            Self::Import(krate, module, import_id) => L::Import(Box::new(LiveImport {
                module_id: LiveModuleId(krate, module),
                import_id,
            })),
        }
    }
}

// Most tokens start on the previous token's line, only a few columns away.
fn write_pos(out: &mut Vec<u8>, previous: TextPos, pos: TextPos) {
    if previous.line == pos.line && pos.column - previous.column < 255 {
        out.push((pos.column - previous.column) as u8);
    } else {
        out.push(255);
        (pos.line - previous.line).ser_bin(out);
        pos.column.ser_bin(out);
    }
}

pub fn compile(source: &str, type_count: usize) -> Result<Vec<u8>, LiveError> {
    let file = LiveFileId::default();
    let tokens = LiveRegistry::tokenize_from_str(source, TextPos::default(), file)?;
    let (doc, classes) = LiveParser::parse_unbound(&tokens, type_count, file)?;
    let mut names = BTreeSet::new();
    let mut strings = HashMap::new();
    let mut out = Vec::new();
    let mut previous = TextPos::default();
    (tokens.len() - 1).ser_bin(&mut out);
    for (index, item) in tokens[..tokens.len() - 1].iter().enumerate() {
        match &item.token {
            LiveToken::Ident(id) => {
                names.insert(*id);
            }
            LiveToken::String(s) => {
                strings.insert(s.as_str(), index as u32);
            }
            _ => {}
        }
        write_pos(&mut out, previous, item.span.start);
        write_pos(&mut out, item.span.start, item.span.end);
        previous = item.span.end;
        item.token.ser_bin(&mut out);
    }
    for nodes in [doc.nodes, doc.edit_info] {
        nodes.len().ser_bin(&mut out);
        for node in nodes {
            if let LiveValue::Import(import) = &node.value {
                names.insert(import.module_id.1);
            }
            node.origin.relative().ser_bin(&mut out);
            node.id.ser_bin(&mut out);
            Value::pack(node.value, &strings).ser_bin(&mut out);
        }
    }
    classes.ser_bin(&mut out);
    doc.link.ser_bin(&mut out);
    doc.identifiers.len().ser_bin(&mut out);
    for id in doc.identifiers {
        id.ser_bin(&mut out);
    }
    // The host interner is not the application's interner. Materialize only
    // the names this module needs, independent of proc-macro invocation order.
    for id in names {
        id.as_string(|s| {
            out.extend_from_slice(s.expect("interned Live identifier").as_bytes());
            out.push(0);
        });
    }
    Ok(out)
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl Reader<'_> {
    fn read<T: DeBin>(&mut self) -> T {
        T::de_bin(&mut self.offset, self.bytes).expect("invalid live_design! data")
    }

    fn position(&mut self, previous: TextPos, base: TextPos) -> TextPos {
        let delta: u8 = self.read();
        if delta != 255 {
            return TextPos {
                line: previous.line,
                column: previous.column + delta as u32,
            };
        }
        let line = previous.line + self.read::<u32>();
        let column = self.read::<u32>() + if line == base.line { base.column } else { 0 };
        TextPos { line, column }
    }

    fn nodes(&mut self, file: LiveFileId, tokens: &[TokenWithSpan]) -> Vec<LiveNode> {
        (0..self.read::<usize>())
            .map(|_| LiveNode {
                origin: LiveNodeOrigin::from_relative(self.read(), file),
                id: self.read(),
                value: self.read::<Value>().unpack(tokens),
            })
            .collect()
    }
}

pub(crate) fn load(
    bytes: &[u8],
    file: LiveFileId,
    base: TextPos,
    types: &[LiveType],
) -> LiveOriginal {
    let mut reader = Reader { bytes, offset: 0 };
    let count: usize = reader.read();
    let mut tokens = Vec::with_capacity(count + 1);
    let mut previous = base;
    for _ in 0..count {
        let start = reader.position(previous, base);
        let end = reader.position(start, base);
        tokens.push(TokenWithSpan {
            span: TextSpan {
                file_id: file,
                start,
                end,
            },
            token: reader.read(),
        });
        previous = end;
    }
    tokens.push(TokenWithSpan {
        span: TextSpan::default(),
        token: LiveToken::Eof,
    });
    let nodes = reader.nodes(file, &tokens);
    let edit_info = reader.nodes(file, &tokens);
    let classes: Vec<u32> = reader.read();
    let link = reader.read();
    let identifiers = (0..reader.read::<usize>())
        .map(|_| reader.read::<LiveId>())
        .collect();
    let names = std::str::from_utf8(&bytes[reader.offset..]).unwrap();
    LiveIdInterner::with(|lut| {
        for name in names.split_terminator('\0') {
            lut.intern(name).expect("conflicting Live identifier");
        }
    });
    let mut doc = LiveOriginal {
        tokens,
        nodes,
        edit_info,
        link,
        identifiers,
        ..Default::default()
    };
    LiveParser::bind_types(&mut doc, &classes, types);
    doc
}
