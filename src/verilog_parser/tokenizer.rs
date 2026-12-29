// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The lexer of the SystemVerilog scanner, with its keyword table, and the token stream.
//!
//! This is a port of `vunit/parsing/verilog/tokenizer.py` and `tokens.py`, and of the parts of
//! `vunit/parsing/tokenizer.py` that they use (`Token`, `TokenStream`, and the locations).
//!
//! The lexer works on bytes.
//! It tries the kinds of tokens in the same order as upstream: directive, string literal, line
//! comment, identifier, escaped newline (which is dropped), newline, white space, block comment,
//! punctuation, and any other character.
//! Not only `\n`, but also `\r\n` and a lone `\r` are newlines, because upstream reads files with
//! universal newlines.
//!
//! A token doesn't contain its text, but refers to a byte range of its [`Source`].
//! Its [`Location`] also has the chain of the macro uses and `` `include `` directives through
//! which the token got into the file.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use camino::Utf8PathBuf;

/// The set of keywords that the lexer recognizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum KeywordSet {
    /// The keywords of IEEE 1800, for SystemVerilog files.
    #[default]
    Sv,
    /// The keywords of IEEE 1364-2005, for Verilog files.
    ///
    /// Words that only IEEE 1800 reserves, such as `package`, `import`, and `interface`, are
    /// identifiers.
    Verilog1364,
}

impl KeywordSet {
    /// Returns the kind of the word `text`, which is either a keyword or an identifier.
    pub(crate) fn classify(self, text: &[u8]) -> Kind {
        let Ok(index) = KEYWORDS.binary_search_by(|(keyword, _)| keyword.as_bytes().cmp(text))
        else {
            return Kind::Identifier;
        };
        let (keyword, verilog) = KEYWORDS[index];
        if self == Self::Verilog1364 && !verilog {
            return Kind::Identifier;
        }
        Kind::Keyword(Keyword::from_text(keyword))
    }
}

/// A keyword.
///
/// Only the keywords that the scanner needs have a variant of their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keyword {
    /// `automatic`
    Automatic,
    /// `begin`
    Begin,
    /// `class`
    Class,
    /// `end`
    End,
    /// `endinterface`
    Endinterface,
    /// `endmodule`
    Endmodule,
    /// `endprimitive`
    Endprimitive,
    /// `endprogram`
    Endprogram,
    /// `extern`
    Extern,
    /// `import`
    Import,
    /// `interface`
    Interface,
    /// `macromodule`
    Macromodule,
    /// `module`
    Module,
    /// `package`
    Package,
    /// `parameter`
    Parameter,
    /// `primitive`
    Primitive,
    /// `program`
    Program,
    /// `static`
    Static,
    /// `string`
    String,
    /// `virtual`
    Virtual,
    /// Any other keyword.
    Other,
}

impl Keyword {
    /// Returns the variant for the reserved word `text`.
    fn from_text(text: &str) -> Self {
        match text {
            "automatic" => Self::Automatic,
            "begin" => Self::Begin,
            "class" => Self::Class,
            "end" => Self::End,
            "endinterface" => Self::Endinterface,
            "endmodule" => Self::Endmodule,
            "endprimitive" => Self::Endprimitive,
            "endprogram" => Self::Endprogram,
            "extern" => Self::Extern,
            "import" => Self::Import,
            "interface" => Self::Interface,
            "macromodule" => Self::Macromodule,
            "module" => Self::Module,
            "package" => Self::Package,
            "parameter" => Self::Parameter,
            "primitive" => Self::Primitive,
            "program" => Self::Program,
            "static" => Self::Static,
            "string" => Self::String,
            "virtual" => Self::Virtual,
            _ => Self::Other,
        }
    }
}

/// The kind of a token.
///
/// Upstream has a separate kind for each keyword.
/// Here, all keywords that the scanner doesn't need are [`Keyword::Other`], and only their text
/// differs.
/// The keyword `string` has the kind of a keyword, whereas upstream gives it the same kind as
/// string literals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A compiler directive or a macro use, that is, a `` ` `` and an identifier.
    Preprocessor,
    /// A string literal.
    String,
    /// A line comment.
    Comment,
    /// An identifier that isn't a keyword.
    Identifier,
    /// A newline.
    Newline,
    /// Spaces and tabs.
    Whitespace,
    /// A block comment.
    MultiComment,
    /// `:`
    Colon,
    /// `;`
    SemiColon,
    /// `::`
    DoubleColon,
    /// `#`
    Hash,
    /// `=`
    Equal,
    /// `(`
    LPar,
    /// `)`
    RPar,
    /// `[`
    LBracket,
    /// `]`
    RBracket,
    /// `{`
    LBrace,
    /// `}`
    RBrace,
    /// `,`
    Comma,
    /// Any other character, including operators.
    Other,
    /// A keyword of the [`KeywordSet`] that the lexer uses.
    Keyword(Keyword),
}

impl Kind {
    /// Returns `true` for identifiers and keywords.
    ///
    /// The scanner accepts both as names of design elements.
    pub(crate) const fn is_name(self) -> bool {
        matches!(self, Self::Identifier | Self::Keyword(_))
    }
}

/// A text to which tokens refer: a file, or the text of a macro that an option defines.
#[derive(Debug)]
pub(crate) struct Source {
    /// The path of the file, or `None` for the text of a macro that an option defines.
    pub(crate) path: Option<Utf8PathBuf>,
    /// The bytes of the text.
    pub(crate) contents: Arc<[u8]>,
}

impl Source {
    /// Returns `true` if `self` and `other` are the same file or the same macro text.
    fn is_same(&self, other: &Self) -> bool {
        match (&self.path, &other.path) {
            (Some(path), Some(other_path)) => path == other_path,
            _ => std::ptr::eq(self, other),
        }
    }
}

/// The location of a token, and how the token got there.
#[derive(Debug, Clone)]
pub(crate) struct Location {
    /// The source of the token.
    pub(crate) source: Arc<Source>,
    /// The byte range of the token in its source.
    pub(crate) range: Range<usize>,
    /// The location of the macro use or `` `include `` directive that inserted the token.
    ///
    /// It can have a `previous` location too, so the locations form a chain.
    /// The chain ends at the file that is scanned.
    pub(crate) previous: Option<Arc<Self>>,
}

impl Location {
    /// Returns the location with `previous` appended to the end of its chain (upstream's
    /// `add_previous`).
    pub(crate) fn with_previous(&self, previous: &Arc<Self>) -> Self {
        Self {
            source: Arc::clone(&self.source),
            range: self.range.clone(),
            previous: Some(match self.previous {
                None => Arc::clone(previous),
                Some(ref own) => Arc::new(own.with_previous(previous)),
            }),
        }
    }

    /// Returns `true` if `self` and `other` have the same byte range in the same source.
    ///
    /// The chains aren't compared (upstream applies `strip_previous` to both).
    pub(crate) fn is_same_point(&self, other: &Self) -> bool {
        self.range == other.range && self.source.is_same(&other.source)
    }

    /// Returns `true` if the token is written in `source` itself.
    ///
    /// This isn't the case if a macro use or an `` `include `` directive inserted it.
    pub(crate) fn is_spelled_in(&self, source: &Arc<Source>) -> bool {
        self.previous.is_none() && Arc::ptr_eq(&self.source, source)
    }

    /// Describes the location and its chain as `path:line` items, innermost first.
    pub(crate) fn describe(&self) -> String {
        let mut description = self.describe_one();
        let mut previous = self.previous.as_deref();
        while let Some(location) = previous {
            description.push_str(" from ");
            description.push_str(&location.describe_one());
            previous = location.previous.as_deref();
        }
        description
    }

    /// Describes the location as `path:line`, without its chain.
    fn describe_one(&self) -> String {
        let contents = &self.source.contents;
        let end = self.range.start.min(contents.len());
        let line = contents[..end]
            .split(|&character| character == b'\n')
            .count();
        match self.source.path {
            Some(ref path) => format!("{path}:{line}"),
            None => format!("<macro defined by an option>:{line}"),
        }
    }
}

/// A token, which consists of its kind and its location.
#[derive(Debug, Clone)]
pub(crate) struct Token {
    /// The kind of the token.
    pub(crate) kind: Kind,
    /// The location of the token.
    pub(crate) location: Location,
}

impl Token {
    /// Returns the value of the token as raw bytes.
    ///
    /// The value doesn't include the `` ` `` of a directive, the quotes of a string literal, or the
    /// delimiters of a comment.
    /// Newlines and punctuation have an empty value.
    pub(crate) fn text(&self) -> &[u8] {
        let Range { start, end } = self.location.range;
        let (start, end) = match self.kind {
            Kind::Preprocessor => (start + 1, end),
            Kind::String => (start + 1, end - 1),
            Kind::Comment => (start + 2, end),
            Kind::MultiComment => (start + 2, end - 2),
            Kind::Newline
            | Kind::Colon
            | Kind::SemiColon
            | Kind::DoubleColon
            | Kind::Hash
            | Kind::Equal
            | Kind::LPar
            | Kind::RPar
            | Kind::LBracket
            | Kind::RBracket
            | Kind::LBrace
            | Kind::RBrace
            | Kind::Comma => (start, start),
            Kind::Identifier | Kind::Whitespace | Kind::Other | Kind::Keyword(_) => (start, end),
        };
        &self.location.source.contents[start..end]
    }

    /// Returns the value of the token in the same form as upstream.
    ///
    /// In a string literal, escaped newlines are removed, and `\"` becomes `"`.
    pub(crate) fn value(&self) -> Cow<'_, str> {
        let text = self.text();
        if self.kind == Kind::String && text.contains(&b'\\') {
            let text = replace(text, b"\\\r\n", b"");
            let text = replace(&text, b"\\\n", b"");
            let text = replace(&text, b"\\\r", b"");
            let text = replace(&text, b"\\\"", b"\"");
            return Cow::Owned(String::from_utf8_lossy(&text).into_owned());
        }
        String::from_utf8_lossy(text)
    }

    /// Returns `true` if the token is the directive or macro use `name`.
    pub(crate) fn is_directive(&self, name: &str) -> bool {
        self.kind == Kind::Preprocessor && self.text() == name.as_bytes()
    }
}

/// Returns `text` with every occurrence of `from` replaced by `to`.
fn replace(text: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if rest.starts_with(from) {
            result.extend_from_slice(to);
            rest = &rest[from.len()..];
        } else {
            result.push(rest[0]);
            rest = &rest[1..];
        }
    }
    result
}

/// Splits the text of `source` into tokens, and drops escaped newlines.
///
/// `previous` is the location of the `` `include `` directive through which `source` is read, if
/// there is one.
pub(crate) fn tokenize(
    source: &Arc<Source>,
    keywords: KeywordSet,
    previous: Option<&Arc<Location>>,
) -> Vec<Token> {
    let contents = &*source.contents;
    let mut tokens = Vec::new();
    let mut position = 0;
    let mut comments_end = true;
    while position < contents.len() {
        let (kind, end) = lex(contents, position, keywords, &mut comments_end);
        if let Some(kind) = kind {
            tokens.push(Token {
                kind,
                location: Location {
                    source: Arc::clone(source),
                    range: position..end,
                    previous: previous.map(Arc::clone),
                },
            });
        }
        position = end;
    }
    tokens
}

/// Reads the token that starts at `start`, and returns its kind and its end.
///
/// The kind is `None` for an escaped newline.
///
/// The function sets `comments_end` to `false` when it finds a `/*` without a `*/` after it.
/// Later calls then don't search the rest of the text again, which would take quadratic time.
fn lex(
    contents: &[u8],
    start: usize,
    keywords: KeywordSet,
    comments_end: &mut bool,
) -> (Option<Kind>, usize) {
    let first = contents[start];
    let next = contents.get(start + 1).copied();
    let word_end = |from: usize| {
        from + contents[from..]
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
            .count()
    };
    match first {
        b'`' if next.is_some_and(|next| next.is_ascii_alphabetic()) => {
            return (Some(Kind::Preprocessor), word_end(start + 1));
        },
        b'"' if start == 0 || contents[start - 1] != b'\\' => {
            if let Some(end) = string_end(contents, start + 1) {
                return (Some(Kind::String), end);
            }
        },
        b'/' if next == Some(b'/') => {
            let length = contents[start..]
                .iter()
                .take_while(|byte| !matches!(byte, b'\n' | b'\r'))
                .count();
            return (Some(Kind::Comment), start + length);
        },
        b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
            let end = word_end(start);
            return (Some(keywords.classify(&contents[start..end])), end);
        },
        b'\\' if matches!(next, Some(b'\n' | b'\r')) => {
            return (None, newline_end(contents, start + 1));
        },
        b'\n' | b'\r' => return (Some(Kind::Newline), newline_end(contents, start)),
        b' ' | b'\t' => {
            let length = contents[start..]
                .iter()
                .take_while(|byte| matches!(byte, b' ' | b'\t'))
                .count();
            return (Some(Kind::Whitespace), start + length);
        },
        _ => {},
    }
    if first == b'/' && next == Some(b'*') && *comments_end {
        match find(&contents[start + 2..], b"*/") {
            Some(offset) => return (Some(Kind::MultiComment), start + 2 + offset + 2),
            None => *comments_end = false,
        }
    }
    let kind = match first {
        b':' if next == Some(b':') => return (Some(Kind::DoubleColon), start + 2),
        b':' => Kind::Colon,
        b';' => Kind::SemiColon,
        b'#' => Kind::Hash,
        b'=' => Kind::Equal,
        b'(' => Kind::LPar,
        b')' => Kind::RPar,
        b'[' => Kind::LBracket,
        b']' => Kind::RBracket,
        b'{' => Kind::LBrace,
        b'}' => Kind::RBrace,
        b',' => Kind::Comma,
        _ => {
            // Take one whole character, including the continuation bytes of its UTF-8 encoding.
            let length = 1 + contents[start + 1..]
                .iter()
                .take_while(|byte| (0x80..0xc0).contains(*byte))
                .count();
            let length = if first >= 0xc0 { length } else { 1 };
            return (Some(Kind::Other), start + length);
        },
    };
    (Some(kind), start + 1)
}

/// Returns the end of the newline (`\r\n`, `\n`, or `\r`) that starts at `start`.
fn newline_end(contents: &[u8], start: usize) -> usize {
    if contents[start] == b'\r' && contents.get(start + 1) == Some(&b'\n') {
        start + 2
    } else {
        start + 1
    }
}

/// Returns the end of the string literal whose text starts at `start`.
///
/// The literal ends with the first `"` that doesn't follow a `\`.
fn string_end(contents: &[u8], start: usize) -> Option<usize> {
    (start..contents.len())
        .find(|&index| contents[index] == b'"' && contents[index - 1] != b'\\')
        .map(|index| index + 1)
}

/// Returns the offset of the first occurrence of `needle` in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// A stream of tokens (upstream's `TokenStream`).
pub(crate) struct TokenStream {
    /// The tokens.
    tokens: Vec<Token>,
    /// The index of the current token.
    index: usize,
}

/// The error for reaching the end of a [`TokenStream`] (upstream's `EOFException`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Eof;

impl TokenStream {
    /// Creates a stream of `tokens`.
    pub(crate) const fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, index: 0 }
    }

    /// Returns `true` if the end of the stream is reached.
    pub(crate) const fn eof(&self) -> bool {
        self.index >= self.tokens.len()
    }

    /// Returns the index of the current token.
    pub(crate) const fn index(&self) -> usize {
        self.index
    }

    /// Skips the tokens that have one of `kinds`, and returns the index of the first other token.
    pub(crate) fn skip_while(&mut self, kinds: &[Kind]) -> usize {
        while self
            .tokens
            .get(self.index)
            .is_some_and(|token| kinds.contains(&token.kind))
        {
            self.index += 1;
        }
        self.index
    }

    /// Skips the tokens up to the next one that has one of `kinds`, and returns the index of that
    /// token.
    pub(crate) fn skip_until(&mut self, kinds: &[Kind]) -> usize {
        while self
            .tokens
            .get(self.index)
            .is_some_and(|token| !kinds.contains(&token.kind))
        {
            self.index += 1;
        }
        self.index
    }

    /// Returns the current token and advances the stream.
    pub(crate) fn pop(&mut self) -> Result<Token, Eof> {
        let token = self.tokens.get(self.index).ok_or(Eof)?.clone();
        self.index += 1;
        Ok(token)
    }

    /// Steps back by one token, so that the next [`pop`](Self::pop) returns the same token again.
    pub(crate) const fn unpop(&mut self) {
        self.index -= 1;
    }

    /// Returns the tokens from `start` up to, but not including, `end`.
    pub(crate) fn slice(&self, start: usize, end: usize) -> Vec<Token> {
        self.tokens[start..end].to_vec()
    }
}

/// The reserved words of IEEE 1800-2023 (Annex B), in byte order.
///
/// The second value tells whether IEEE 1364-2005 reserves the word too.
const KEYWORDS: [(&str, bool); 248] = [
    ("accept_on", false),
    ("alias", false),
    ("always", true),
    ("always_comb", false),
    ("always_ff", false),
    ("always_latch", false),
    ("and", true),
    ("assert", false),
    ("assign", true),
    ("assume", false),
    ("automatic", true),
    ("before", false),
    ("begin", true),
    ("bind", false),
    ("bins", false),
    ("binsof", false),
    ("bit", false),
    ("break", false),
    ("buf", true),
    ("bufif0", true),
    ("bufif1", true),
    ("byte", false),
    ("case", true),
    ("casex", true),
    ("casez", true),
    ("cell", true),
    ("chandle", false),
    ("checker", false),
    ("class", false),
    ("clocking", false),
    ("cmos", true),
    ("config", true),
    ("const", false),
    ("constraint", false),
    ("context", false),
    ("continue", false),
    ("cover", false),
    ("covergroup", false),
    ("coverpoint", false),
    ("cross", false),
    ("deassign", true),
    ("default", true),
    ("defparam", true),
    ("design", true),
    ("disable", true),
    ("dist", false),
    ("do", false),
    ("edge", true),
    ("else", true),
    ("end", true),
    ("endcase", true),
    ("endchecker", false),
    ("endclass", false),
    ("endclocking", false),
    ("endconfig", true),
    ("endfunction", true),
    ("endgenerate", true),
    ("endgroup", false),
    ("endinterface", false),
    ("endmodule", true),
    ("endpackage", false),
    ("endprimitive", true),
    ("endprogram", false),
    ("endproperty", false),
    ("endsequence", false),
    ("endspecify", true),
    ("endtable", true),
    ("endtask", true),
    ("enum", false),
    ("event", true),
    ("eventually", false),
    ("expect", false),
    ("export", false),
    ("extends", false),
    ("extern", false),
    ("final", false),
    ("first_match", false),
    ("for", true),
    ("force", true),
    ("foreach", false),
    ("forever", true),
    ("fork", true),
    ("forkjoin", false),
    ("function", true),
    ("generate", true),
    ("genvar", true),
    ("global", false),
    ("highz0", true),
    ("highz1", true),
    ("if", true),
    ("iff", false),
    ("ifnone", true),
    ("ignore_bins", false),
    ("illegal_bins", false),
    ("implements", false),
    ("implies", false),
    ("import", false),
    ("incdir", true),
    ("include", true),
    ("initial", true),
    ("inout", true),
    ("input", true),
    ("inside", false),
    ("instance", true),
    ("int", false),
    ("integer", true),
    ("interconnect", false),
    ("interface", false),
    ("intersect", false),
    ("join", true),
    ("join_any", false),
    ("join_none", false),
    ("large", true),
    ("let", false),
    ("liblist", true),
    ("library", true),
    ("local", false),
    ("localparam", true),
    ("logic", false),
    ("longint", false),
    ("macromodule", true),
    ("matches", false),
    ("medium", true),
    ("modport", false),
    ("module", true),
    ("nand", true),
    ("negedge", true),
    ("nettype", false),
    ("new", false),
    ("nexttime", false),
    ("nmos", true),
    ("nor", true),
    ("noshowcancelled", true),
    ("not", true),
    ("notif0", true),
    ("notif1", true),
    ("null", false),
    ("or", true),
    ("output", true),
    ("package", false),
    ("packed", false),
    ("parameter", true),
    ("pmos", true),
    ("posedge", true),
    ("primitive", true),
    ("priority", false),
    ("program", false),
    ("property", false),
    ("protected", false),
    ("pull0", true),
    ("pull1", true),
    ("pulldown", true),
    ("pullup", true),
    ("pulsestyle_ondetect", true),
    ("pulsestyle_onevent", true),
    ("pure", false),
    ("rand", false),
    ("randc", false),
    ("randcase", false),
    ("randsequence", false),
    ("rcmos", true),
    ("real", true),
    ("realtime", true),
    ("ref", false),
    ("reg", true),
    ("reject_on", false),
    ("release", true),
    ("repeat", true),
    ("restrict", false),
    ("return", false),
    ("rnmos", true),
    ("rpmos", true),
    ("rtran", true),
    ("rtranif0", true),
    ("rtranif1", true),
    ("s_always", false),
    ("s_eventually", false),
    ("s_nexttime", false),
    ("s_until", false),
    ("s_until_with", false),
    ("scalared", true),
    ("sequence", false),
    ("shortint", false),
    ("shortreal", false),
    ("showcancelled", true),
    ("signed", true),
    ("small", true),
    ("soft", false),
    ("solve", false),
    ("specify", true),
    ("specparam", true),
    ("static", false),
    ("string", false),
    ("strong", false),
    ("strong0", true),
    ("strong1", true),
    ("struct", false),
    ("super", false),
    ("supply0", true),
    ("supply1", true),
    ("sync_accept_on", false),
    ("sync_reject_on", false),
    ("table", true),
    ("tagged", false),
    ("task", true),
    ("this", false),
    ("throughout", false),
    ("time", true),
    ("timeprecision", false),
    ("timeunit", false),
    ("tran", true),
    ("tranif0", true),
    ("tranif1", true),
    ("tri", true),
    ("tri0", true),
    ("tri1", true),
    ("triand", true),
    ("trior", true),
    ("trireg", true),
    ("type", false),
    ("typedef", false),
    ("union", false),
    ("unique", false),
    ("unique0", false),
    ("unsigned", true),
    ("until", false),
    ("until_with", false),
    ("untyped", false),
    ("use", true),
    ("uwire", true),
    ("var", false),
    ("vectored", true),
    ("virtual", false),
    ("void", false),
    ("wait", true),
    ("wait_order", false),
    ("wand", true),
    ("weak", false),
    ("weak0", true),
    ("weak1", true),
    ("while", true),
    ("wildcard", false),
    ("wire", true),
    ("with", false),
    ("within", false),
    ("wor", true),
    ("xnor", true),
    ("xor", true),
];
