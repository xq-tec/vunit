// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Conditional analysis of VHDL files: the directives `` `if ``, `` `elsif ``, `` `else ``, and
//! `` `end `` (IEEE 1076-2019 24.2), which work in the files of every standard.
//!
//! [`blanked`] replaces the directives and the text that they exclude by spaces, so that
//! [`crate::vhdl_parser`] finds only the design units and tests that riSim analyzes, at their
//! offsets.
//! The result depends on the file's [`ConditionalSettings`].
//!
//! It follows riSim's analyzer, hydrolyze, on which this crate doesn't depend; riSim's tests check
//! that the two agree:
//! - a directive in a comment, a string literal, or a protected envelope is none, but excluded text
//!   is searched for directives line by line, whatever it contains;
//! - an identifier that isn't defined is the empty string, and a condition with a mistake is false;
//! - a directive counts also if other text precedes it on its line, which the analyzer reports.
//!
//! Mistakes aren't reported here, since the analyzer does.
//! One difference is left: the text of a `-- psl` comment is a comment here, also with the option
//! `psl-comments`, so a `/*` in it doesn't start one that hides directives.
//!
//! AI NOTICE: Generated, minimally reviewed.

#![expect(
    clippy::string_slice,
    reason = "every index is the start or the end of a character that was found in the text"
)]

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::LazyLock;

use regex::bytes::Regex;
use regex::bytes::RegexBuilder;
use thiserror::Error;

use crate::sources::ContentHash;
use crate::spec::Encoding;
use crate::spec::Options;
use crate::vhdl_standard::VhdlStandard;

/// The standard conditional analysis identifiers (24.2.2), which only the tool defines.
pub const STANDARD_IDENTIFIERS: [&str; 6] = [
    "VHDL_VERSION",
    "TOOL_TYPE",
    "TOOL_VENDOR",
    "TOOL_NAME",
    "TOOL_EDITION",
    "TOOL_VERSION",
];

/// The reserved words of VHDL-2008 and VHDL-2019 (15.10), in lowercase and sorted.
///
/// VHDL-2008 alone reserves `assume_guarantee` and `restrict_guarantee`, and VHDL-2019 alone
/// `private`, `view`, and `vpkg`.
pub const RESERVED_WORDS: [&str; 118] = [
    "abs",
    "access",
    "after",
    "alias",
    "all",
    "and",
    "architecture",
    "array",
    "assert",
    "assume",
    "assume_guarantee",
    "attribute",
    "begin",
    "block",
    "body",
    "buffer",
    "bus",
    "case",
    "component",
    "configuration",
    "constant",
    "context",
    "cover",
    "default",
    "disconnect",
    "downto",
    "else",
    "elsif",
    "end",
    "entity",
    "exit",
    "fairness",
    "file",
    "for",
    "force",
    "function",
    "generate",
    "generic",
    "group",
    "guarded",
    "if",
    "impure",
    "in",
    "inertial",
    "inout",
    "is",
    "label",
    "library",
    "linkage",
    "literal",
    "loop",
    "map",
    "mod",
    "nand",
    "new",
    "next",
    "nor",
    "not",
    "null",
    "of",
    "on",
    "open",
    "or",
    "others",
    "out",
    "package",
    "parameter",
    "port",
    "postponed",
    "private",
    "procedure",
    "process",
    "property",
    "protected",
    "pure",
    "range",
    "record",
    "register",
    "reject",
    "release",
    "rem",
    "report",
    "restrict",
    "restrict_guarantee",
    "return",
    "rol",
    "ror",
    "select",
    "sequence",
    "severity",
    "shared",
    "signal",
    "sla",
    "sll",
    "sra",
    "srl",
    "strong",
    "subtype",
    "then",
    "to",
    "transport",
    "type",
    "unaffected",
    "units",
    "until",
    "use",
    "variable",
    "view",
    "vmode",
    "vpkg",
    "vprop",
    "vunit",
    "wait",
    "when",
    "while",
    "with",
    "xnor",
    "xor",
];

/// The deepest nesting of parentheses in a condition, as in hydrolyze.
const MAX_CONDITION_DEPTH: u32 = 64;

/// The values of the standard conditional analysis identifiers that describe the tool (24.2.2),
/// which the application sets; `VHDL_VERSION` follows from the standard of the file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolIdentifiers {
    /// `TOOL_TYPE`.
    pub tool_type: String,
    /// `TOOL_VENDOR`.
    pub vendor: String,
    /// `TOOL_NAME`.
    pub name: String,
    /// `TOOL_EDITION`.
    pub edition: String,
    /// `TOOL_VERSION`.
    pub version: String,
}

/// What decides which text of a VHDL file its directives exclude.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConditionalSettings {
    /// The standard of the file, whose year is `VHDL_VERSION`.
    pub standard: VhdlStandard,
    /// The encoding of the file; by default Latin-1.
    pub encoding: Option<Encoding>,
    /// The values of the user's identifiers, by their names in lowercase.
    pub defines: BTreeMap<String, String>,
    /// The other standard identifiers.
    pub tool: ToolIdentifiers,
}

impl ConditionalSettings {
    /// The settings of a file with the standard `standard` in a library with the effective options
    /// `options`.
    pub fn new(standard: VhdlStandard, options: &Options, tool: &ToolIdentifiers) -> Self {
        Self {
            standard,
            encoding: options.encoding,
            defines: options
                .vhdl_defines
                .iter()
                .filter_map(|(name, value)| Some((name.clone(), value.clone()?)))
                .collect(),
            tool: tool.clone(),
        }
    }

    /// The hash of the settings, which tells the parse results of a file with directives apart.
    pub fn hash(&self) -> ContentHash {
        let Self {
            standard,
            encoding,
            defines,
            tool:
                ToolIdentifiers {
                    tool_type,
                    vendor,
                    name,
                    edition,
                    version,
                },
        } = self;
        let mut text = Vec::new();
        let mut add = |part: &str| {
            text.extend_from_slice(&(part.len() as u64).to_le_bytes());
            text.extend_from_slice(part.as_bytes());
        };
        add(standard.vunit_name());
        add(encoding.unwrap_or(Encoding::Latin1).name());
        for part in [tool_type, vendor, name, edition, version] {
            add(part);
        }
        for (define, value) in defines {
            add(define);
            add(value);
        }
        ContentHash::of(&text)
    }

    /// The value of the identifier `name`, in any case; an undefined one is the empty string.
    fn value(&self, name: &str) -> &str {
        let [version, tool_type, vendor, tool_name, edition, tool_version] = STANDARD_IDENTIFIERS;
        let standard = [
            (
                version,
                match self.standard {
                    VhdlStandard::Vhdl1993 => "1993",
                    VhdlStandard::Vhdl2002 => "2002",
                    VhdlStandard::Vhdl2008 => "2008",
                    VhdlStandard::Vhdl2019 => "2019",
                },
            ),
            (tool_type, self.tool.tool_type.as_str()),
            (vendor, self.tool.vendor.as_str()),
            (tool_name, self.tool.name.as_str()),
            (edition, self.tool.edition.as_str()),
            (tool_version, self.tool.version.as_str()),
        ];
        standard
            .into_iter()
            .find(|(identifier, _)| identifier.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
            .or_else(|| self.defines.get(&name.to_lowercase()).map(String::as_str))
            .unwrap_or_default()
    }
}

/// Why [`check_define`] rejects a definition of `vhdl-defines`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum DefineError {
    /// The name is no basic identifier, or a word that VHDL-2008 reserves.
    #[error("the name must be a VHDL identifier and no reserved word")]
    InvalidName,
    /// The name is one of the [`STANDARD_IDENTIFIERS`].
    #[error("a standard identifier can't be redefined")]
    StandardIdentifier,
    /// The value has a character outside of Latin-1.
    #[error("the value may only have Latin-1 characters")]
    InvalidValue,
}

/// Checks the name of a conditional analysis identifier that a user defines.
///
/// # Errors
///
/// Fails if `name` is no basic identifier, is a word that VHDL-2008 reserves, or is one of the
/// [`STANDARD_IDENTIFIERS`].
pub fn check_define_name(name: &str) -> Result<(), DefineError> {
    if !is_conditional_identifier(name, VhdlStandard::Vhdl2008) {
        return Err(DefineError::InvalidName);
    }
    if STANDARD_IDENTIFIERS
        .iter()
        .any(|standard| standard.eq_ignore_ascii_case(name))
    {
        return Err(DefineError::StandardIdentifier);
    }
    Ok(())
}

/// Checks the definition of the conditional analysis identifier `name` as `value` by a user, as
/// `risim analyze --vhdl-define` does.
///
/// # Errors
///
/// Fails like [`check_define_name`], and if `value` has a character that the type `CHARACTER`
/// lacks.
pub fn check_define(name: &str, value: &str) -> Result<(), DefineError> {
    check_define_name(name)?;
    if value.chars().any(|character| character > '\u{ff}') {
        return Err(DefineError::InvalidValue);
    }
    Ok(())
}

static DIRECTIVE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(clippy::unwrap_used, reason = "the regex is a valid constant")]
    RegexBuilder::new("`(?:if|elsif|else|end|warning|error)")
        .unicode(false)
        .case_insensitive(true)
        .build()
        .unwrap()
});

/// Whether `contents` may have directives of the conditional analysis, so that [`blanked`] changes
/// them and depends on the settings; `false` for nearly all files.
pub fn may_have_directives(contents: &[u8]) -> bool {
    DIRECTIVE_RE.is_match(contents)
}

/// Returns the contents of a VHDL file with its conditional analysis directives and the text that
/// they exclude under `settings` replaced by spaces.
///
/// Line separators stay, and so do all offsets.
pub fn blanked<'contents>(
    contents: &'contents [u8],
    settings: &ConditionalSettings,
) -> Cow<'contents, [u8]> {
    if !may_have_directives(contents) {
        return Cow::Borrowed(contents);
    }
    // The analyzer rejects a file that isn't valid in its encoding.
    let utf8 = (settings.encoding == Some(Encoding::Utf8))
        .then(|| str::from_utf8(contents).ok())
        .flatten();
    let text = utf8.map_or_else(
        || Cow::Owned(contents.iter().copied().map(char::from).collect()),
        Cow::Borrowed,
    );
    let mut result = contents.to_vec();
    // The offset in the text up to which is counted, and the offset of it in the contents.
    let (mut counted, mut offset) = (0, 0);
    let mut contents_offset = |position: usize| {
        let part = &text[counted..position];
        offset += if utf8.is_some() {
            part.len()
        } else {
            part.chars().count()
        };
        counted = position;
        offset
    };
    for hidden in hidden_ranges(&text, settings) {
        let start = contents_offset(hidden.start);
        let end = contents_offset(hidden.end);
        for byte in &mut result[start..end] {
            if !matches!(byte, b'\n' | b'\r') {
                *byte = b' ';
            }
        }
    }
    Cow::Owned(result)
}

/// Returns the ranges of the directives of `text` and of the text that they exclude, in order.
///
/// The loop finds the directives as hydrolyze's lexer does, for which it reads just enough of the
/// other lexical elements: what can contain a `` ` ``, a quotation mark, or the start of a comment.
fn hidden_ranges(text: &str, settings: &ConditionalSettings) -> Vec<Range<usize>> {
    let mut hidden = Vec::new();
    let mut open: Vec<OpenIf> = Vec::new();
    let mut position = 0;
    // Whether an apostrophe starts an attribute or a qualified expression here, not a character
    // literal.
    let mut after_name = false;
    let mut after_apostrophe = false;
    while let Some(character) = text[position..].chars().next() {
        let rest = &text[position..];
        let follows_apostrophe = std::mem::take(&mut after_apostrophe);
        let length = match character {
            _ if rest.starts_with("--") => line_length(rest),
            _ if rest.starts_with("/*") => {
                rest[2..].find("*/").map_or(rest.len(), |end| 2 + end + 2)
            },
            '\t' | ' ' | '\u{a0}' | '\u{b}' | '\u{c}' | '\n' | '\r' => character.len_utf8(),
            '"' | '\\' => {
                let closed = delimited_length(rest, character);
                after_name = closed.is_some();
                closed.unwrap_or_else(|| 1 + rest[1..].find(is_control).unwrap_or(rest.len() - 1))
            },
            '\'' => {
                let mut following = rest.chars().skip(1);
                let literal = following
                    .next()
                    .filter(|&literal| !after_name && is_graphic(literal))
                    .filter(|_| following.next() == Some('\''));
                after_name = literal.is_some();
                after_apostrophe = literal.is_none();
                literal.map_or(1, |literal| 2 + literal.len_utf8())
            },
            '0'..='9' => {
                after_name = false;
                let digits = rest
                    .find(|other: char| !(other.is_ascii_digit() || other == '_'))
                    .unwrap_or(rest.len());
                digits + usize::from(rest[digits..].starts_with(['e', 'E']))
            },
            // The digits of a based literal are no name.
            '#' => {
                after_name = false;
                let digits = 1 + rest[1..]
                    .find(|other| !(is_word_character(other) || other == '.'))
                    .unwrap_or(rest.len() - 1);
                let closing = usize::from(rest[digits..].starts_with('#'));
                let exponent = closing == 1 && rest[digits + closing..].starts_with(['e', 'E']);
                digits + closing + usize::from(exponent)
            },
            _ if is_letter(character) => {
                let length = word_length(rest);
                let word = &rest[..length];
                after_name = follows_apostrophe
                    || word.eq_ignore_ascii_case("all")
                    || !is_reserved(word, settings.standard);
                length
            },
            '`' => {
                let line = line_length(rest);
                if let Some((directive, _)) = Directive::read(rest) {
                    let mut end = position + line;
                    hidden.push(position..end);
                    if directive.excludes(&rest[..line], settings, &mut open) {
                        end += separator_length(&text[end..]);
                        let excluded = excluded_length(&text[end..]);
                        hidden.push(end..end + excluded);
                        end += excluded;
                    }
                    end - position
                } else if begins_envelope(&rest[1..line]) {
                    line + envelope_length(&rest[line..])
                } else {
                    line
                }
            },
            _ => {
                after_name = matches!(character, ')' | ']') || rest.starts_with(">>");
                if rest.starts_with(">>") {
                    2
                } else {
                    character.len_utf8()
                }
            },
        };
        position += length;
    }
    hidden
}

/// A directive that decides which text is excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Directive {
    /// `` `if ``.
    If,
    /// `` `elsif ``.
    Elsif,
    /// `` `else ``.
    Else,
    /// `` `end ``.
    End,
    /// `` `warning `` or `` `error ``, which only report.
    Message,
}

/// An `` `if `` whose `` `end `` hasn't been read yet.
#[derive(Debug, Clone, Copy)]
struct OpenIf {
    /// Whether one of its branches so far is included.
    taken: bool,
    /// Whether its `` `else `` was read.
    in_else: bool,
}

impl Directive {
    /// Returns the directive at the start of `text`, and the text after its word.
    fn read(text: &str) -> Option<(Self, &str)> {
        let rest = text.strip_prefix('`')?;
        let (word, rest) = rest.split_at(word_length(rest));
        [
            ("if", Self::If),
            ("elsif", Self::Elsif),
            ("else", Self::Else),
            ("end", Self::End),
            ("warning", Self::Message),
            ("error", Self::Message),
        ]
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(word))
        .map(|(_, directive)| (directive, rest))
    }

    /// Evaluates the directive, whose line is `line`, with the open `` `if ``s `open`, and returns
    /// whether the text after it is excluded.
    fn excludes(self, line: &str, settings: &ConditionalSettings, open: &mut Vec<OpenIf>) -> bool {
        let holds = || {
            Self::read(line)
                .and_then(|(_, condition)| Condition::evaluate(condition, settings))
                .unwrap_or(false)
        };
        match self {
            Self::If => {
                let taken = holds();
                open.push(OpenIf {
                    taken,
                    in_else: false,
                });
                !taken
            },
            Self::Elsif | Self::Else => {
                // Without an `if`, it is only an error.
                let Some(branches) = open.last_mut() else {
                    return false;
                };
                if branches.in_else {
                    return true;
                }
                branches.in_else = self == Self::Else;
                let included = !branches.taken && (branches.in_else || holds());
                branches.taken |= included;
                !included
            },
            Self::End => {
                open.pop();
                false
            },
            Self::Message => false,
        }
    }
}

/// A token of a condition.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token<'line> {
    /// An identifier or reserved word.
    Word(&'line str),
    /// The value of a string literal.
    Text(String),
    /// A relational operator.
    Relation(&'line str),
    /// `(`.
    Left,
    /// `)`.
    Right,
    /// Anything else, such as a string literal without its closing quotation mark.
    Other,
    /// The end of the line, or a comment up to it.
    End,
}

/// A recursive descent parser and evaluator of a condition; `None` is a mistake in it.
struct Condition<'line> {
    /// The text after the current token.
    rest: &'line str,
    /// The current token.
    token: Token<'line>,
    settings: &'line ConditionalSettings,
}

impl<'line> Condition<'line> {
    /// Evaluates `text`, a condition and `then`.
    fn evaluate(text: &'line str, settings: &'line ConditionalSettings) -> Option<bool> {
        let mut condition = Self {
            rest: text,
            token: Token::End,
            settings,
        };
        condition.advance();
        let value = condition.expression(0)?;
        if !condition.at_word("then") {
            return None;
        }
        condition.advance();
        (condition.token == Token::End).then_some(value)
    }

    /// Reads relations joined by one logical operator.
    fn expression(&mut self, depth: u32) -> Option<bool> {
        let mut value = self.relation(depth)?;
        let mut first = None;
        while let Token::Word(word) = self.token
            && let Some(operator) = ["and", "or", "xor", "xnor"]
                .into_iter()
                .find(|operator| operator.eq_ignore_ascii_case(word))
        {
            if first.is_some_and(|first| first != operator) {
                return None;
            }
            first = Some(operator);
            self.advance();
            let right = self.relation(depth)?;
            value = match operator {
                "and" => value && right,
                "or" => value || right,
                "xor" => value != right,
                _ => value == right,
            };
        }
        Some(value)
    }

    /// Reads a relation, or a condition in parentheses with an optional `not`.
    fn relation(&mut self, depth: u32) -> Option<bool> {
        if self.at_word("not") {
            self.advance();
            return self.parenthesized(depth).map(|value| !value);
        }
        let Token::Word(name) = self.token else {
            return self.parenthesized(depth);
        };
        if !is_conditional_identifier(name, self.settings.standard) {
            return None;
        }
        self.advance();
        let Token::Relation(relation) = self.token else {
            return None;
        };
        self.advance();
        let Token::Text(text) = std::mem::replace(&mut self.token, Token::Other) else {
            return None;
        };
        self.advance();
        // The code points of Latin-1 are the positions of `CHARACTER`, UTF-8 keeps their order,
        // and a prefix is less, as in 9.2.3.
        let ordering = self.settings.value(name).cmp(text.as_str());
        Some(match relation {
            "=" => ordering.is_eq(),
            "/=" => ordering.is_ne(),
            "<" => ordering.is_lt(),
            "<=" => ordering.is_le(),
            ">" => ordering.is_gt(),
            _ => ordering.is_ge(),
        })
    }

    /// Reads a condition in parentheses.
    fn parenthesized(&mut self, depth: u32) -> Option<bool> {
        if self.token != Token::Left || depth == MAX_CONDITION_DEPTH {
            return None;
        }
        self.advance();
        let value = self.expression(depth + 1)?;
        if self.token != Token::Right {
            return None;
        }
        self.advance();
        Some(value)
    }

    /// Whether the current token is the word `word`, in any case.
    const fn at_word(&self, word: &str) -> bool {
        matches!(self.token, Token::Word(other) if other.eq_ignore_ascii_case(word))
    }

    /// Reads the next token, after white space and delimited comments.
    fn advance(&mut self) {
        let mut rest = self.rest.trim_start_matches(is_blank);
        while let Some((_, after)) = rest
            .strip_prefix("/*")
            .and_then(|comment| comment.split_once("*/"))
        {
            rest = after.trim_start_matches(is_blank);
        }
        let (token, length) = match rest.chars().next() {
            None => (Token::End, 0),
            Some(_) if rest.starts_with("--") => (Token::End, rest.len()),
            Some('(') => (Token::Left, 1),
            Some(')') => (Token::Right, 1),
            // A character outside of Latin-1, which UTF-8 files can have, is a mistake too.
            Some('"') => delimited_length(rest, '"')
                .filter(|&length| rest[..length].chars().all(is_graphic))
                .map_or((Token::Other, rest.len()), |length| {
                    let text = rest[1..length - 1].replace("\"\"", "\"");
                    (Token::Text(text), length)
                }),
            Some(first) if is_word_character(first) => {
                let length = word_length(rest);
                (Token::Word(&rest[..length]), length)
            },
            Some(first) => ["=", "/=", "<=", "<", ">=", ">"]
                .into_iter()
                .find(|operator| rest.starts_with(operator))
                .map_or_else(
                    || (Token::Other, first.len_utf8()),
                    |operator| (Token::Relation(operator), operator.len()),
                ),
        };
        self.token = token;
        self.rest = &rest[length..];
    }
}

/// Returns the length of the excluded text at the start of `text`, which starts at the start of a
/// line: up to the directive that ends its branch, or up to the end of the text.
///
/// Only the lines that start with a directive count, whatever they are in, since 24.2.1 excludes
/// lines; those between a nested `` `if `` and its `` `end `` are excluded too.
fn excluded_length(text: &str) -> usize {
    let mut depth = 0_u32;
    find_line(text, |line| {
        match Directive::read(line) {
            Some((Directive::If, _)) => depth += 1,
            Some((Directive::Elsif | Directive::Else | Directive::End, _)) if depth == 0 => {
                return true;
            },
            Some((Directive::End, _)) => depth -= 1,
            _ => {},
        }
        false
    })
}

/// Whether the tool directive with the text `directive` after its `` ` `` starts a protected
/// envelope, whose content is no VHDL.
fn begins_envelope(directive: &str) -> bool {
    let (word, payload) = directive.split_at(word_length(directive));
    word.eq_ignore_ascii_case("protect") && starts_with_word(payload, "begin_protected")
}

/// Returns the length of the content of a protected envelope at the start of `text`, up to the
/// directive that ends it, or up to the end of the text.
fn envelope_length(text: &str) -> usize {
    find_line(text, |line| {
        line.strip_prefix('`')
            .and_then(|directive| Some((directive.get(..7)?, directive.get(7..)?)))
            .is_some_and(|(word, payload)| {
                word.eq_ignore_ascii_case("protect") && starts_with_word(payload, "end_protected")
            })
    })
}

/// Returns the offset of the first line of `text`, without its leading white space, for which
/// `matches` holds, or the length of `text`.
fn find_line(text: &str, mut matches: impl FnMut(&str) -> bool) -> usize {
    let mut start = 0;
    loop {
        let line = &text[start..];
        let content = line.trim_start_matches(is_blank);
        if matches(content) {
            return text.len() - content.len();
        }
        match line.find(is_end_of_line) {
            Some(end) => start += end + 1,
            None => return text.len(),
        }
    }
}

/// Whether `text`, after leading white space, starts with the word `word`, in any case.
fn starts_with_word(text: &str, word: &str) -> bool {
    let text = text.trim_start_matches(is_blank);
    text[..word_length(text)].eq_ignore_ascii_case(word)
}

/// Returns the length of the string literal or extended identifier at the start of `text`, which
/// starts with its `delimiter`, or `None` if it isn't closed before a control character.
fn delimited_length(text: &str, delimiter: char) -> Option<usize> {
    let mut characters = text.char_indices().skip(1).peekable();
    while let Some((index, character)) = characters.next() {
        if character == delimiter {
            if characters.next_if(|&(_, next)| next == delimiter).is_none() {
                return Some(index + 1);
            }
        } else if is_control(character) {
            return None;
        }
    }
    None
}

/// Returns the length of the line at the start of `text`, without its end.
fn line_length(text: &str) -> usize {
    text.find(is_end_of_line).unwrap_or(text.len())
}

/// Returns the length of the line separator at the start of `text`, or 0.
fn separator_length(text: &str) -> usize {
    if text.starts_with("\r\n") {
        2
    } else {
        usize::from(text.starts_with(['\n', '\r']))
    }
}

/// Returns the length of the characters of a basic identifier at the start of `text`.
fn word_length(text: &str) -> usize {
    text.find(|character| !is_word_character(character))
        .unwrap_or(text.len())
}

/// Whether `name` is a basic identifier (15.4.2) that `standard` doesn't reserve.
fn is_conditional_identifier(name: &str, standard: VhdlStandard) -> bool {
    name.starts_with(is_letter)
        && name.chars().all(is_word_character)
        && !name.contains("__")
        && !name.ends_with('_')
        && !is_reserved(name, standard)
}

/// Whether `standard` reserves `word`, in any case (15.10); the standards before VHDL-2008 count
/// as VHDL-2008.
fn is_reserved(word: &str, standard: VhdlStandard) -> bool {
    let word = word.to_ascii_lowercase();
    let is_2019 = standard == VhdlStandard::Vhdl2019;
    match word.as_str() {
        "assume_guarantee" | "restrict_guarantee" => !is_2019,
        "private" | "view" | "vpkg" => is_2019,
        word => RESERVED_WORDS.binary_search(&word).is_ok(),
    }
}

/// Whether `character` is a letter of a basic identifier.
const fn is_letter(character: char) -> bool {
    matches!(
        character,
        'A'..='Z' | 'a'..='z' | '\u{c0}'..='\u{d6}' | '\u{d8}'..='\u{f6}' | '\u{f8}'..='\u{ff}'
    )
}

/// Whether `character` is a letter, a digit, or an underline.
const fn is_word_character(character: char) -> bool {
    is_letter(character) || matches!(character, '0'..='9' | '_')
}

/// Whether `character` is white space within a line.
const fn is_blank(character: char) -> bool {
    matches!(character, '\t' | ' ' | '\u{a0}')
}

/// Whether `character` ends a line, as VT and FF do too (15.3).
const fn is_end_of_line(character: char) -> bool {
    matches!(character, '\n' | '\r' | '\u{b}' | '\u{c}')
}

/// Whether `character` is a control character, which ends a string literal without its closing
/// quotation mark.
const fn is_control(character: char) -> bool {
    matches!(character, '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

/// Whether `character` is a graphic character (15.2).
const fn is_graphic(character: char) -> bool {
    matches!(character, '\u{20}'..='\u{7e}' | '\u{a0}'..='\u{ff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The settings with the identifiers `defines`, and a tool with the name `riSim`.
    fn settings(defines: &[(&str, &str)]) -> ConditionalSettings {
        ConditionalSettings {
            defines: defines
                .iter()
                .map(|&(name, value)| (name.to_lowercase(), value.to_owned()))
                .collect(),
            tool: ToolIdentifiers {
                name: "riSim".to_owned(),
                ..ToolIdentifiers::default()
            },
            ..ConditionalSettings::default()
        }
    }

    /// The words of `text` that remain, separated by spaces.
    fn remaining(text: &str) -> String {
        let blanked = blanked(
            text.as_bytes(),
            &settings(&[("BOARD", "a"), ("LEVEL", "10")]),
        );
        assert_eq!(blanked.len(), text.len());
        let blanked = String::from_utf8_lossy(&blanked);
        blanked.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Whether `condition` holds.
    fn holds(condition: &str) -> bool {
        match remaining(&format!("`if {condition}\nyes\n`else\nno\n`end if\n")).as_str() {
            "yes" => true,
            "no" => false,
            other => panic!("{condition}: {other}"),
        }
    }

    #[test]
    fn conditions() {
        for condition in [
            "BOARD = \"a\" then",
            "board=\"a\"THEN -- comment",
            "BOARD /* x */ /= \"b\" then /* y */",
            "MISSING = \"\" then",
            "LEVEL < \"2\" then",
            "LEVEL >= \"10\" then",
            "BOARD > \"A\" then",
            "VHDL_VERSION = \"2008\" and tool_name = \"riSim\" then",
            "not (BOARD = \"b\") then",
            "(BOARD = \"b\" or LEVEL = \"10\") and BOARD = \"a\" then",
            "BOARD = \"b\" xnor LEVEL = \"1\" then",
            "BOARD = \"a\" xor LEVEL = \"1\" then",
            "BOARD /= \"say \"\"a\"\"\" then",
        ] {
            assert!(holds(condition), "{condition}");
        }
        for condition in [
            "BOARD = \"b\" then",
            "BOARD <= \"A\" then",
            // mistakes
            "BOARD = \"a\"",
            "BOARD = \"a\" then more",
            "BOARD = \"a then",
            "BOARD then",
            "entity = \"\" then",
            "\"a\" = BOARD then",
            "not BOARD = \"b\" then",
            "(BOARD = \"a\" then",
            "BOARD = \"a\" and LEVEL = \"10\" or BOARD = \"a\" then",
        ] {
            assert!(!holds(condition), "{condition}");
        }
        let nested = |depth: usize| {
            format!(
                "{}BOARD = \"a\"{} then",
                "(".repeat(depth),
                ")".repeat(depth)
            )
        };
        assert!(holds(&nested(64)));
        assert!(!holds(&nested(65)));
    }

    #[test]
    fn branches_and_nesting() {
        let text = "0 `if BOARD = \"b\" then
1
`if BOARD = \"a\" then
2
`else
3
`end if
`elsif BOARD = \"a\" then
4
  `IF LEVEL = \"10\" then
5
`end
`elsif LEVEL = \"10\" then
6
`else
7
`end if
8
`warning \"text\"
9
";
        assert_eq!(remaining(text), "0 4 5 8 9");
        // stray directives and a missing `end`
        assert_eq!(remaining("`else\n1\n`end if\n2\n"), "1 2");
        assert_eq!(remaining("1\n`if BOARD = \"b\" then\n2\n"), "1");
        assert_eq!(
            remaining("`if BOARD = \"a\" then\n1\n`else\n2\n`else\n3\n`end if\n4"),
            "1 4"
        );
    }

    /// Directives count only where the lexer sees one, but excluded text isn't read as VHDL.
    #[test]
    fn directives_in_other_lexical_elements() {
        let excluding = "\n`if BOARD = \"b\" then\nexcluded\n`end if\ny";
        let hidden = |start: &str| !remaining(&format!("{start}{excluding}")).contains("excluded");
        for start in [
            "",
            "-- /*",
            "/* */",
            "c := '\"';",
            "c := character'('\"');",
            "a'length",
            "\"--\"",
            "\\/*\\",
            "x\"0F\" & 16#ff#",
            "s'(\"/*\")",
        ] {
            assert!(hidden(start), "{start}");
        }
        for start in ["/*", "`protect begin_protected"] {
            assert!(!hidden(start), "{start}");
        }
        assert!(hidden(
            "`protect begin_protected\n/* \"\n`protect end_protected"
        ));
        // An unclosed string in excluded text, and a directive in a comment there.
        assert_eq!(
            remaining("`if BOARD = \"b\" then\n\" /*\n`else\n1\n`end if\n"),
            "1"
        );
        assert_eq!(
            remaining("-- `if BOARD = \"b\" then\n1"),
            "-- `if BOARD = \"b\" then 1"
        );
    }

    /// Every separator of lines ends a directive, and line feeds and carriage returns stay.
    #[test]
    fn line_separators() {
        for separator in ["\n", "\r\n", "\r", "\u{b}", "\u{c}"] {
            let lines = ["`if BOARD = \"b\" then", "1", "`else", "2", "`end if", "3"];
            assert_eq!(remaining(&lines.join(separator)), "2 3", "{separator:?}");
        }
        let blanked = blanked(b"`if A = \"b\" then\r\nab\n`end\nc", &settings(&[]));
        assert_eq!(&*blanked, b"                \r\n  \n    \nc");
    }

    /// The offsets are those of the contents in both encodings, which also decide what a value is.
    #[test]
    fn encodings() {
        let latin1_settings = settings(&[("A", "\u{e4}")]);
        let text = "-- \u{e4}\u{df}\n`if A = \"\u{e4}\" then\nx\n`else\ny\n`end if\nz";
        let latin1: Vec<u8> = text.chars().map(|character| character as u8).collect();
        let kept = |contents: &[u8], file_settings: &ConditionalSettings| {
            let blanked = blanked(contents, file_settings);
            assert_eq!(blanked.len(), contents.len());
            let words: Vec<u8> = blanked[contents.len() - 20..]
                .iter()
                .copied()
                .filter(u8::is_ascii_alphabetic)
                .collect();
            words
        };
        assert_eq!(kept(&latin1, &latin1_settings), b"xz");
        assert_eq!(kept(text.as_bytes(), &latin1_settings), b"yz");
        let utf8_settings = ConditionalSettings {
            encoding: Some(Encoding::Utf8),
            ..latin1_settings
        };
        assert_eq!(kept(text.as_bytes(), &utf8_settings), b"xz");
        // A character outside of Latin-1 is a mistake in the condition.
        let beyond = "`if A /= \"\u{3b1}\" then\nx\n`else\ny\n`end if\nz";
        assert_eq!(kept(beyond.as_bytes(), &utf8_settings), b"yz");
    }

    #[test]
    fn files_without_directives_are_borrowed() {
        for contents in ["entity e is end;", "`protect begin", "x : `foo"] {
            assert!(matches!(
                blanked(contents.as_bytes(), &settings(&[])),
                Cow::Borrowed(_)
            ));
        }
    }

    #[test]
    fn definitions() {
        assert!(RESERVED_WORDS.is_sorted());
        assert_eq!(check_define("Board_1", "a = \"b\""), Ok(()));
        // a reserved word of VHDL-2019 only
        assert_eq!(check_define("view", ""), Ok(()));
        for name in [
            "", "1a", "_a", "a_", "a__b", "a b", "\\a\\", "Entity", "\u{3b1}",
        ] {
            assert_eq!(
                check_define(name, ""),
                Err(DefineError::InvalidName),
                "{name}"
            );
        }
        for name in STANDARD_IDENTIFIERS {
            assert_eq!(
                check_define(&name.to_lowercase(), ""),
                Err(DefineError::StandardIdentifier)
            );
        }
        assert_eq!(check_define("a", "\u{100}"), Err(DefineError::InvalidValue));
    }

    /// Every setting changes the hash.
    #[test]
    fn hashes() {
        let base = settings(&[("A", "bc")]);
        let mut others = vec![
            settings(&[("AB", "c")]),
            settings(&[]),
            ConditionalSettings {
                standard: VhdlStandard::Vhdl2019,
                ..base.clone()
            },
            ConditionalSettings {
                encoding: Some(Encoding::Utf8),
                ..base.clone()
            },
        ];
        let mut version = base.clone();
        version.tool.version = "1".to_owned();
        others.push(version);
        for other in others {
            assert_ne!(other.hash(), base.hash(), "{other:?}");
        }
        assert_eq!(base.clone().hash(), base.hash());
    }
}
