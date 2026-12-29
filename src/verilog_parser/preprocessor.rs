// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! The preprocessor of the SystemVerilog scanner, which works on tokens.
//!
//! This is a port of `vunit/parsing/verilog/preprocess.py`.
//! The preprocessor treats the directives as follows:
//!
//! - It evaluates `` `define ``, `` `undef ``, `` `undefineall ``, `` `ifdef ``, `` `ifndef ``,
//!   `` `elsif ``, `` `else ``, `` `endif ``, and `` `include ``.
//! - It skips protected regions, which `` `pragma protect begin_protected `` starts.
//! - It drops `` `timescale ``, `` `default_nettype ``, and `` `unconnected_drive `` together with
//!   the rest of their line.
//! - It drops any other directive and any undefined macro, but their arguments remain in the
//!   tokens.
//!   Of any other `` `pragma ``, it also drops the first word and, if that is `protect`,
//!   the second one.
//!
//! It deviates from upstream in the following points:
//!
//! - **Include search:** A quoted `` `include `` searches the directory of the including file and
//!   then the include directories, as in hydrolyze.
//!   Upstream searches the directory of the top file instead of that of the including file.
//!   Paths are normalized without accessing the file system.
//! - **Defaults of formal arguments:** A default may have several tokens, and white space may
//!   surround the `=`.
//!   A default may also be empty, as in `(a=, b=)`.
//!   Upstream always takes the one token after `=`, even if it is `,` or `)`.
//! - **Empty actual arguments:** They take the default (IEEE 1800 22.5.1).
//!   Upstream leaves them empty.
//! - **Conditions:** The condition of `` `ifdef ``, `` `ifndef ``, and `` `elsif `` may be an
//!   `ifdef_macro_expression` in parentheses (IEEE 1800-2023 22.6).
//!   Upstream accepts only a name.
//! - **`` `resetall ``:** Unlike in upstream, it doesn't undefine the macros (IEEE 1800 22.3).
//! - **Macro text directly after the name:** In a `` `define `` whose name is followed by neither
//!   white space nor `(`, the macro text starts there.
//!   Upstream fails.
//! - **Limits:** A directive or macro use is dropped if macros, includes, and conditional blocks
//!   nest too deeply ([`MAX_DEPTH`]), or if macros and includes produce too many tokens
//!   ([`MAX_TOKENS`]).
//!   This is reported as a problem.
//! - **Failures:** Upstream doesn't catch the exception if the file ends within a `` `pragma ``.
//!   Here, this is a problem like any other.
//!
//! Problems are collected, and [`scan`](super::scan) logs them at debug level only, because
//! hydrolyze reports the real errors.

use std::fmt;
use std::hash::BuildHasher as _;
use std::io;
use std::sync::Arc;

use camino::Utf8Component;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use rustc_hash::FxBuildHasher;
use rustc_hash::FxHashMap;

use super::SvInclude;
use super::tokenizer::Eof;
use super::tokenizer::KeywordSet;
use super::tokenizer::Kind;
use super::tokenizer::Location;
use super::tokenizer::Source;
use super::tokenizer::Token;
use super::tokenizer::TokenStream;
use super::tokenizer::tokenize;

/// The maximum nesting depth of macro expansions, includes, and conditional blocks together.
///
/// Upstream has no such constant and relies on Python's recursion limit.
const MAX_DEPTH: usize = 200;

/// The maximum number of tokens that all macro expansions and include files of one file may
/// produce.
///
/// Without this limit, a short file could take practically forever, because macros can grow
/// exponentially: for example, in a chain of macros that each use the previous one twice.
/// Tokens of nested expansions are counted once for each level.
/// The UVM package (`uvm_pkg.sv`) needs about 630,000 tokens.
const MAX_TOKENS: usize = 1 << 22;

/// The macros that are defined at one point of the preprocessing.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Defines {
    /// The macros by name.
    macros: FxHashMap<String, Arc<Macro>>,
    /// The sum of the hashes of all macro names.
    ///
    /// It stands for the set of names when two points of the preprocessing are compared.
    /// Upstream uses `hash(frozenset(defines.keys()))`.
    names_hash: u64,
}

impl Defines {
    /// Creates an empty set of macros.
    pub fn new() -> Self {
        Self::default()
    }

    /// Defines the macro `name`, and replaces an earlier macro of this name.
    ///
    /// The arguments have the form of the `defines` options.
    /// `formals` contains the formal arguments with their parentheses, such as `(a, b=1)`, and
    /// `text` is the macro text.
    /// If `formals` can't be parsed, the macro has no formal arguments.
    pub fn define(&mut self, name: &str, formals: Option<&str>, text: &str) {
        let tokens_of = |option_text: &str| {
            let source = Arc::new(Source {
                path: None,
                contents: Arc::from(option_text.as_bytes()),
            });
            tokenize(&source, KeywordSet::Sv, None)
        };
        let (args, defaults) = formals
            .and_then(|formals| {
                let mut stream = TokenStream::new(tokens_of(formals));
                stream.skip_while(&[Kind::Whitespace]);
                let lpar = stream.pop().ok().filter(|token| token.kind == Kind::LPar)?;
                parse_formals(lpar, &mut stream).ok()
            })
            .unwrap_or_default();
        self.insert(Macro {
            name: name.to_owned(),
            tokens: tokens_of(text),
            args,
            defaults,
        });
    }

    /// Removes the macro `name`, and returns `true` if it was defined.
    pub fn undefine(&mut self, name: &str) -> bool {
        if self.macros.remove(name).is_some() {
            self.names_hash = self.names_hash.wrapping_sub(name_hash(name));
            true
        } else {
            false
        }
    }

    /// Returns `true` if the macro `name` is defined.
    pub fn contains(&self, name: &str) -> bool {
        self.macros.contains_key(name)
    }

    /// Returns the names of the macros, in no particular order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.macros.keys().map(String::as_str)
    }

    /// Returns the number of macros.
    pub fn len(&self) -> usize {
        self.macros.len()
    }

    /// Returns `true` if no macro is defined.
    pub fn is_empty(&self) -> bool {
        self.macros.is_empty()
    }

    /// Returns the macro `name`, or `None` if it isn't defined.
    pub(crate) fn get(&self, name: &str) -> Option<&Arc<Macro>> {
        self.macros.get(name)
    }

    /// Defines `macro_`, and replaces an earlier macro of the same name.
    pub(crate) fn insert(&mut self, macro_: Macro) {
        let hash = name_hash(&macro_.name);
        if self
            .macros
            .insert(macro_.name.clone(), Arc::new(macro_))
            .is_none()
        {
            self.names_hash = self.names_hash.wrapping_add(hash);
        }
    }

    /// Removes every macro.
    fn clear(&mut self) {
        self.macros.clear();
        self.names_hash = 0;
    }
}

impl fmt::Debug for Defines {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names: Vec<&str> = self.names().collect();
        names.sort_unstable();
        formatter.debug_tuple("Defines").field(&names).finish()
    }
}

/// Returns the hash of a macro name for [`Defines::names_hash`].
fn name_hash(name: &str) -> u64 {
    FxBuildHasher.hash_one(name)
}

/// A `` `define `` macro with zero or more formal arguments.
#[derive(Debug, Clone)]
pub(crate) struct Macro {
    /// The name.
    pub(crate) name: String,
    /// The macro text, without the newline that ends it.
    pub(crate) tokens: Vec<Token>,
    /// The names of the formal arguments.
    pub(crate) args: Vec<String>,
    /// The default of each formal argument, if it has one.
    pub(crate) defaults: Vec<Option<Vec<Token>>>,
}

impl PartialEq for Macro {
    /// Compares everything except the locations of the tokens.
    fn eq(&self, other: &Self) -> bool {
        let same_tokens = |left: &[Token], right: &[Token]| {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| left.kind == right.kind && left.text() == right.text())
        };
        self.name == other.name
            && self.args == other.args
            && same_tokens(&self.tokens, &other.tokens)
            && self.defaults.len() == other.defaults.len()
            && self
                .defaults
                .iter()
                .zip(&other.defaults)
                .all(|(left, right)| match (left, right) {
                    (Some(left), Some(right)) => same_tokens(left, right),
                    (None, None) => true,
                    _ => false,
                })
    }
}

impl Eq for Macro {}

impl Macro {
    /// Creates a macro with the name `name`, without formal arguments and with an empty text.
    const fn empty(name: String) -> Self {
        Self {
            name,
            tokens: Vec::new(),
            args: Vec::new(),
            defaults: Vec::new(),
        }
    }

    /// Expands the macro that `token` uses, and takes the actual arguments from `stream`.
    fn expand_from_stream(
        &self,
        token: &Token,
        stream: &mut TokenStream,
        previous: &Arc<Location>,
    ) -> Result<Vec<Token>, Problem> {
        let mut values = Vec::new();
        if !self.args.is_empty() {
            values = parse_macro_actuals(token, stream)?.map_err(|Eof| {
                Problem::warning("EOF reached when parsing `define actuals", &token.location)
            })?;
            // An empty actual argument takes the default (IEEE 1800 22.5.1).
            for (value, default) in values.iter_mut().zip(&self.defaults) {
                if let Some(default) = default
                    && value
                        .iter()
                        .all(|item| matches!(item.kind, Kind::Whitespace | Kind::Newline))
                {
                    value.clone_from(default);
                }
            }
            if values.len() < self.args.len() {
                for index in values.len()..self.args.len() {
                    let Some(Some(default)) = self.defaults.get(index) else {
                        return Err(Problem::warning(
                            format!("Missing value for argument {}", self.args[index]),
                            &token.location,
                        ));
                    };
                    values.push(default.clone());
                }
            } else if values.len() > self.args.len() {
                return Err(Problem::warning(
                    format!(
                        "Too many arguments got {} expected {}",
                        values.len(),
                        self.args.len()
                    ),
                    &token.location,
                ));
            }
        }
        Ok(self.expand(&values, previous))
    }

    /// Expands the macro with the actual arguments `values`.
    ///
    /// `previous` is the location of the macro use, which becomes a part of the location of each
    /// token.
    fn expand(&self, values: &[Vec<Token>], previous: &Arc<Location>) -> Vec<Token> {
        let mut tokens = Vec::with_capacity(self.tokens.len());
        for token in &self.tokens {
            let arg = (token.kind == Kind::Identifier)
                .then(|| {
                    self.args
                        .iter()
                        .position(|arg| arg.as_bytes() == token.text())
                })
                .flatten();
            match arg {
                Some(index) => tokens.extend(values[index].iter().cloned()),
                None => tokens.push(token.clone()),
            }
        }
        for token in &mut tokens {
            token.location = token.location.with_previous(previous);
        }
        tokens
    }
}

/// Parses the actual arguments of a macro use, such as `1` and `2` in `` `macro(1, 2) ``.
///
/// The inner result is an error if the stream ends before the closing parenthesis.
/// The outer result is an error if there is no argument list.
fn parse_macro_actuals(
    macro_token: &Token,
    stream: &mut TokenStream,
) -> Result<Result<Vec<Vec<Token>>, Eof>, Problem> {
    stream.skip_while(&[Kind::Whitespace]);
    let Ok(token) = stream.pop() else {
        return Ok(Err(Eof));
    };
    if token.kind != Kind::LPar {
        return Err(Problem::warning(
            "Bad `define argument list",
            &macro_token.location,
        ));
    }
    Ok(parse_macro_values(stream))
}

/// Parses the actual arguments of a macro use, from after the `(` to the closing `)`.
fn parse_macro_values(stream: &mut TokenStream) -> Result<Vec<Vec<Token>>, Eof> {
    let mut value = Vec::new();
    let mut values = Vec::new();
    let (mut bracket_count, mut brace_count, mut par_count) = (0_i32, 0_i32, 0_i32);
    let mut token = stream.pop()?;
    while !(token.kind == Kind::RPar && par_count == 0) {
        match token.kind {
            Kind::LBracket => bracket_count += 1,
            Kind::RBracket => bracket_count -= 1,
            Kind::LBrace => brace_count += 1,
            Kind::RBrace => brace_count -= 1,
            Kind::LPar => par_count += 1,
            Kind::RPar => par_count -= 1,
            _ => {},
        }
        if token.kind == Kind::Comma && bracket_count == 0 && brace_count == 0 && par_count == 0 {
            values.push(std::mem::take(&mut value));
        } else {
            value.push(token);
        }
        token = stream.pop()?;
    }
    values.push(value);
    Ok(values)
}

/// The formal arguments of a macro and their defaults.
type Formals = (Vec<String>, Vec<Option<Vec<Token>>>);

/// Parses the formal arguments of a `` `define ``, from the `(` to the closing `)`.
///
/// A default extends to the next `,` or `)` that is outside parentheses, brackets, and braces.
/// White space around it is dropped, and it may be empty (IEEE 1800 22.5.1).
fn parse_formals(lpar: Token, stream: &mut TokenStream) -> Result<Formals, Eof> {
    let mut args = Vec::new();
    let mut defaults = Vec::new();
    let mut token = lpar;
    while token.kind != Kind::RPar {
        if token.kind == Kind::Identifier {
            args.push(token.value().into_owned());
            stream.skip_while(&[Kind::Whitespace]);
            token = stream.pop()?;
            let mut default = None;
            if token.kind == Kind::Equal {
                stream.skip_while(&[Kind::Whitespace]);
                let mut depth = 0_i32;
                let mut value = Vec::new();
                token = stream.pop()?;
                while depth > 0 || !matches!(token.kind, Kind::Comma | Kind::RPar) {
                    depth += nesting(token.kind);
                    value.push(token);
                    token = stream.pop()?;
                }
                while value
                    .last()
                    .is_some_and(|last| last.kind == Kind::Whitespace)
                {
                    value.pop();
                }
                default = Some(value);
            }
            defaults.push(default);
        } else {
            token = stream.pop()?;
        }
    }
    Ok((args, defaults))
}

/// Returns how a token of the kind `kind` changes the nesting of parentheses, brackets, and braces.
const fn nesting(kind: Kind) -> i32 {
    match kind {
        Kind::LPar | Kind::LBracket | Kind::LBrace => 1,
        Kind::RPar | Kind::RBracket | Kind::RBrace => -1,
        _ => 0,
    }
}

/// The severity of a [`Problem`], which is the level at which upstream logs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Severity {
    /// Something that can also happen in valid code, such as a macro that only a simulator defines,
    /// or a missing include file.
    Debug,
    /// Invalid code.
    Warning,
    /// A circular macro expansion or include, or an exceeded limit.
    Error,
}

/// A problem that the preprocessor or a finder has found.
#[derive(Debug, Clone)]
pub(crate) struct Problem {
    /// How serious the problem is.
    pub(crate) severity: Severity,
    /// The message, in most cases with the wording of upstream.
    pub(crate) message: String,
    /// Where the problem is.
    pub(crate) location: Location,
}

impl Problem {
    /// Creates a problem of severity `Debug`.
    pub(crate) fn debug(message: impl Into<String>, location: &Location) -> Self {
        Self::new(Severity::Debug, message, location)
    }

    /// Creates a problem of severity `Warning`.
    pub(crate) fn warning(message: impl Into<String>, location: &Location) -> Self {
        Self::new(Severity::Warning, message, location)
    }

    /// Creates a problem of severity `Error`.
    pub(crate) fn error(message: impl Into<String>, location: &Location) -> Self {
        Self::new(Severity::Error, message, location)
    }

    /// Creates a problem.
    fn new(severity: Severity, message: impl Into<String>, location: &Location) -> Self {
        Self {
            severity,
            message: message.into(),
            location: location.clone(),
        }
    }
}

/// The reason why the processing of a directive stopped early.
enum Stop {
    /// The directive has a problem that must be reported.
    Problem(Problem),
    /// The stream ended within the directive.
    Eof,
    /// The limit [`MAX_TOKENS`] is exceeded, which was already reported for an earlier directive.
    Exhausted,
}

impl From<Problem> for Stop {
    fn from(problem: Problem) -> Self {
        Self::Problem(problem)
    }
}

impl From<Eof> for Stop {
    fn from(Eof: Eof) -> Self {
        Self::Eof
    }
}

/// A point at which a macro is expanded or a file is included.
///
/// If the same point occurs again within itself, the expansion or include is circular.
/// The names of the defined macros matter too, because a file can include itself with different
/// macros and end the recursion that way.
struct Point {
    /// The location of the macro use or the `` `include `` directive.
    location: Location,
    /// The value of [`Defines::names_hash`] at this point.
    names_hash: u64,
}

impl Point {
    /// Returns `true` if `self` and `other` are the same point.
    fn is_same(&self, other: &Self) -> bool {
        self.names_hash == other.names_hash && self.location.is_same_point(&other.location)
    }
}

/// The preprocessor of one file (upstream's `VerilogPreprocessor`).
pub(crate) struct Preprocessor<'a, R> {
    /// The keywords with which include files are tokenized.
    keywords: KeywordSet,
    /// The include directories, which are searched after the directory of the including file.
    include_dirs: &'a [Utf8PathBuf],
    /// Reads an include file.
    file_reader: R,
    /// The macros that are defined at the current point.
    pub(crate) defines: Defines,
    /// The `` `include `` directives in the order in which they were processed, including those
    /// whose file wasn't found.
    pub(crate) included: Vec<SvInclude>,
    /// The problems in the order in which they were found.
    pub(crate) problems: Vec<Problem>,
    /// The macro uses that are being expanded, outermost first.
    macro_trace: Vec<Point>,
    /// The `` `include `` directives that are being processed, outermost first.
    include_trace: Vec<Point>,
    /// The current nesting depth of macro expansions, includes, and conditional blocks.
    depth: usize,
    /// The number of tokens that macro expansions and include files may still produce.
    pub(crate) budget: usize,
    /// Whether the budget was exceeded, so that this isn't reported again.
    exhausted: bool,
}

impl<'a, R> Preprocessor<'a, R>
where
    R: FnMut(&Utf8Path) -> io::Result<Arc<[u8]>>,
{
    /// Creates a preprocessor that starts with the macros `defines`, and reads include files with
    /// `file_reader`.
    pub(crate) const fn new(
        keywords: KeywordSet,
        include_dirs: &'a [Utf8PathBuf],
        defines: Defines,
        file_reader: R,
    ) -> Self {
        Self {
            keywords,
            include_dirs,
            file_reader,
            defines,
            included: Vec::new(),
            problems: Vec::new(),
            macro_trace: Vec::new(),
            include_trace: Vec::new(),
            depth: 0,
            budget: MAX_TOKENS,
            exhausted: false,
        }
    }

    /// Preprocesses `tokens`, which belong to the file `current`.
    ///
    /// The result contains no directives, and all macros are expanded.
    pub(crate) fn preprocess(&mut self, tokens: Vec<Token>, current: &Source) -> Vec<Token> {
        let mut stream = TokenStream::new(tokens);
        let mut result = Vec::new();
        while let Ok(token) = stream.pop() {
            if token.kind != Kind::Preprocessor {
                result.push(token);
                continue;
            }
            match self.directive(&token, &mut stream, current) {
                Ok(output) => result.extend(output),
                Err(Stop::Problem(problem)) => self.problems.push(problem),
                Err(Stop::Exhausted) => {},
                Err(Stop::Eof) => self.problems.push(Problem::warning(
                    format!("EOF reached when parsing `{}", token.value()),
                    &token.location,
                )),
            }
        }
        result
    }

    /// Processes the directive or macro use `token`, and returns the tokens that replace it.
    fn directive(
        &mut self,
        token: &Token,
        stream: &mut TokenStream,
        current: &Source,
    ) -> Result<Vec<Token>, Stop> {
        match &*token.value() {
            "define" => {
                let macro_ = define(token, stream)?;
                self.defines.insert(macro_);
            },
            "undef" => undef(token, stream, &mut self.defines)?,
            "undefineall" => self.defines.clear(),
            "include" => return self.include(token, stream, current),
            "ifdef" | "ifndef" => {
                let branch = if_statement(token, stream, &self.defines)?;
                self.enter(token)?;
                let result = self.preprocess(branch, current);
                self.depth -= 1;
                return Ok(result);
            },
            "timescale" | "default_nettype" | "unconnected_drive" => {
                stream.skip_until(&[Kind::Newline]);
            },
            "pragma" => {
                stream.skip_while(&[Kind::Whitespace]);
                if stream.pop()?.text() == b"protect" {
                    stream.skip_while(&[Kind::Whitespace]);
                    if stream.pop()?.text() == b"begin_protected" {
                        skip_protected_region(stream)?;
                    }
                }
            },
            // IEEE 1800 22.3 says that `resetall doesn't affect macros.
            "resetall" | "celldefine" | "endcelldefine" | "nounconnected_drive" => {},
            name if self.defines.contains(name) => {
                return self.expand_macro(token, stream, current);
            },
            _ => {
                return Err(Problem::debug("Verilog undefined name", &token.location).into());
            },
        }
        Ok(Vec::new())
    }

    /// Enters a nested macro expansion, include, or conditional block at `token`.
    ///
    /// The caller must decrement [`Self::depth`] when it leaves.
    fn enter(&mut self, token: &Token) -> Result<(), Problem> {
        if self.depth >= MAX_DEPTH {
            return Err(Problem::error(
                "Macro expansions, includes, and conditional blocks nest too deeply",
                &token.location,
            ));
        }
        self.depth += 1;
        Ok(())
    }

    /// Takes `count` tokens from the budget, for the macro expansion or include at `token`.
    ///
    /// If the budget is exceeded, only the first call returns a problem.
    fn spend(&mut self, count: usize, token: &Token) -> Result<(), Stop> {
        if let Some(rest) = self.budget.checked_sub(count) {
            self.budget = rest;
            return Ok(());
        }
        if self.exhausted {
            return Err(Stop::Exhausted);
        }
        self.exhausted = true;
        Err(Problem::error(
            "Macro expansions and includes produce too many tokens",
            &token.location,
        )
        .into())
    }

    /// Expands the macro that `macro_token` uses, and preprocesses the expansion.
    fn expand_macro(
        &mut self,
        macro_token: &Token,
        stream: &mut TokenStream,
        current: &Source,
    ) -> Result<Vec<Token>, Stop> {
        let name = macro_token.value();
        let Some(macro_) = self.defines.get(&name).map(Arc::clone) else {
            return Err(Problem::debug("Verilog undefined name", &macro_token.location).into());
        };
        let point = Point {
            location: macro_token.location.clone(),
            names_hash: self.defines.names_hash,
        };
        if self.macro_trace.iter().any(|traced| traced.is_same(&point)) {
            return Err(Problem::error(
                format!("Circular macro expansion of {name} detected"),
                &macro_token.location,
            )
            .into());
        }
        let previous = Arc::new(macro_token.location.clone());
        let expanded = macro_.expand_from_stream(macro_token, stream, &previous)?;
        self.spend(expanded.len(), macro_token)?;
        self.enter(macro_token)?;
        self.macro_trace.push(point);
        let tokens = self.preprocess(expanded, current);
        self.macro_trace.pop();
        self.depth -= 1;
        Ok(tokens)
    }

    /// Processes the `` `include `` directive `token`, and returns the preprocessed tokens of the
    /// include file.
    fn include(
        &mut self,
        token: &Token,
        stream: &mut TokenStream,
        current: &Source,
    ) -> Result<Vec<Token>, Stop> {
        stream.skip_while(&[Kind::Whitespace]);
        let Ok(argument) = stream.pop() else {
            return Err(Problem::warning(
                "EOF reached when parsing `include argument",
                &token.location,
            )
            .into());
        };
        let file_name_token = match argument.kind {
            Kind::Preprocessor => {
                let name = argument.value();
                if !self.defines.contains(&name) {
                    return Err(Problem::warning(
                        "Verilog `include argument not defined",
                        &argument.location,
                    )
                    .into());
                }
                let expanded = self.expand_macro(&argument, stream, current)?;
                let Some(first) = expanded.into_iter().next() else {
                    return Err(Problem::warning(
                        format!("Verilog `include has bad argument, empty define `{name}"),
                        &argument.location,
                    )
                    .into());
                };
                if first.kind != Kind::String {
                    return Err(Problem::warning(
                        "Verilog `include has bad argument",
                        &first.location,
                    )
                    .into());
                }
                first
            },
            Kind::String => argument,
            _ => {
                return Err(
                    Problem::warning("Verilog `include bad argument", &argument.location).into(),
                );
            },
        };

        let spelling = file_name_token.value().into_owned();
        let found = self.find_included_file(&spelling, current);
        self.included.push(SvInclude {
            spelling: spelling.clone(),
            path: found.as_ref().map(|(path, _)| path.clone()),
        });
        let Some((path, contents)) = found else {
            // This is only a debug message, because simulators have many built-in include files.
            return Err(Problem::debug(
                format!("Could not find `include file {spelling}"),
                &file_name_token.location,
            )
            .into());
        };

        let point = Point {
            location: token.location.clone(),
            names_hash: self.defines.names_hash,
        };
        if self
            .include_trace
            .iter()
            .any(|traced| traced.is_same(&point))
        {
            return Err(Problem::error(
                format!("Circular `include of {spelling} detected"),
                &file_name_token.location,
            )
            .into());
        }
        let source = Arc::new(Source {
            path: Some(path),
            contents,
        });
        let previous = Arc::new(token.location.clone());
        let tokens = tokenize(&source, self.keywords, Some(&previous));
        self.spend(tokens.len(), token)?;
        self.enter(token)?;
        self.include_trace.push(point);
        let tokens = self.preprocess(tokens, &source);
        self.include_trace.pop();
        self.depth -= 1;
        Ok(tokens)
    }

    /// Finds and reads the file `spelling` for an `` `include `` directive in `current`.
    ///
    /// The search starts in the directory of `current` and continues in the include directories, as
    /// in hydrolyze.
    fn find_included_file(
        &mut self,
        spelling: &str,
        current: &Source,
    ) -> Option<(Utf8PathBuf, Arc<[u8]>)> {
        let own = current
            .path
            .as_deref()
            .and_then(Utf8Path::parent)
            .map(Utf8Path::to_owned);
        for directory in own.iter().chain(self.include_dirs) {
            let candidate = normalize(&directory.join(spelling));
            match (self.file_reader)(&candidate) {
                Ok(contents) => return Some((candidate, contents)),
                Err(error) => {
                    if error.kind() != io::ErrorKind::NotFound {
                        tracing::debug!(path = %candidate, %error, "failed to read an include file");
                    }
                },
            }
        }
        None
    }
}

/// Processes a `` `define `` directive, and returns the macro that it defines.
fn define(define_token: &Token, stream: &mut TokenStream) -> Result<Macro, Problem> {
    stream.skip_while(&[Kind::Whitespace, Kind::Newline]);
    let Ok(name_token) = stream.pop() else {
        return Err(Problem::warning(
            "Verilog `define without argument",
            &define_token.location,
        ));
    };
    if name_token.kind != Kind::Identifier {
        return Err(Problem::warning(
            "Verilog `define invalid name",
            &name_token.location,
        ));
    }
    let name = name_token.value().into_owned();

    let Ok(token) = stream.pop() else {
        return Ok(Macro::empty(name));
    };
    let (args, defaults) = match token.kind {
        Kind::Newline => return Ok(Macro::empty(name)),
        Kind::Whitespace => (Vec::new(), Vec::new()),
        Kind::LPar => {
            let location = token.location.clone();
            parse_formals(token, stream).map_err(|Eof| {
                Problem::warning("EOF reached when parsing `define argument list", &location)
            })?
        },
        // The macro text starts directly after the name; upstream fails here.
        _ => {
            stream.unpop();
            (Vec::new(), Vec::new())
        },
    };

    stream.skip_while(&[Kind::Whitespace]);
    let start = stream.index();
    let end = stream.skip_until(&[Kind::Newline]);
    let _newline = stream.pop();
    Ok(Macro {
        name,
        tokens: stream.slice(start, end),
        args,
        defaults,
    })
}

/// Processes an `` `undef `` directive.
fn undef(
    undef_token: &Token,
    stream: &mut TokenStream,
    defines: &mut Defines,
) -> Result<(), Problem> {
    stream.skip_while(&[Kind::Whitespace, Kind::Newline]);
    let Ok(name_token) = stream.pop() else {
        return Err(Problem::warning(
            "EOF reached when parsing `undef",
            &undef_token.location,
        ));
    };
    if name_token.kind != Kind::Identifier {
        return Err(Problem::warning(
            "Bad argument to `undef",
            &name_token.location,
        ));
    }
    if !defines.undefine(&name_token.value()) {
        return Err(Problem::warning(
            "`undef argument was not previously defined",
            &name_token.location,
        ));
    }
    Ok(())
}

/// Processes an `` `ifdef `` or `` `ifndef `` directive up to its `` `endif ``.
///
/// Returns the tokens of the branch that is taken, which still have to be preprocessed.
fn if_statement(
    if_token: &Token,
    stream: &mut TokenStream,
    defines: &Defines,
) -> Result<Vec<Token>, Stop> {
    let mut result = Vec::new();
    let mut taken = condition(if_token, stream, defines)?;
    let mut any_taken = taken;
    let mut count = 1_usize;
    loop {
        let next = stream.pop()?;
        if next.kind == Kind::Preprocessor {
            if next.is_directive("ifdef") || next.is_directive("ifndef") {
                count += 1;
            } else if next.is_directive("endif") {
                count -= 1;
                if count == 0 {
                    break;
                }
            }
        }

        if count == 1 && next.is_directive("else") {
            stream.skip_while(&[Kind::Newline]);
            taken = !any_taken;
            any_taken = true;
        } else if count == 1 && next.is_directive("elsif") {
            let holds = condition(&next, stream, defines)?;
            taken = holds && !any_taken;
            any_taken |= taken;
        } else if taken {
            result.push(next);
        }
    }
    stream.skip_while(&[Kind::Newline]);
    Ok(result)
}

/// Reads the condition of `directive` and the newlines after it, and returns whether it holds.
///
/// For `` `ifndef ``, the result is negated.
/// The condition is a macro name, or an `ifdef_macro_expression` in parentheses (IEEE 1800-2023
/// 22.6), for example `(A && !(B || C))`.
fn condition(directive: &Token, stream: &mut TokenStream, defines: &Defines) -> Result<bool, Stop> {
    stream.skip_while(&[Kind::Whitespace]);
    let arg = stream.pop()?;
    let bad_argument = || {
        Problem::warning(
            format!("Bad argument to `{}", directive.value()),
            &arg.location,
        )
    };
    let holds = match arg.kind {
        Kind::Identifier => defines.contains(&arg.value()),
        Kind::LPar => condition_operands(stream, defines)?
            .and_then(|operands| evaluate_condition(&operands))
            .ok_or_else(bad_argument)?,
        _ => return Err(bad_argument().into()),
    };
    stream.skip_while(&[Kind::Newline]);
    Ok(holds != directive.is_directive("ifndef"))
}

/// An operand or operator of an `ifdef_macro_expression`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Condition {
    /// A macro name, and whether the macro is defined.
    Name(bool),
    /// `!`
    Not,
    /// `&&`
    And,
    /// `||`
    Or,
    /// `->`
    Implies,
    /// `<->`
    Equivalent,
    /// `(`
    Open,
    /// `)`
    Close,
}

/// Reads an `ifdef_macro_expression` whose opening `(` was already consumed.
///
/// Returns its operands and operators, from the opening `(` to the matching `)`.
/// The result is `None` if the expression contains an invalid token or a newline, or if its
/// parentheses nest more than [`MAX_DEPTH`] deep.
/// A newline isn't consumed.
fn condition_operands(
    stream: &mut TokenStream,
    defines: &Defines,
) -> Result<Option<Vec<Condition>>, Eof> {
    /// Consumes the next token if it is the punctuation `text`, and returns whether it was.
    fn next_is(stream: &mut TokenStream, text: &[u8]) -> Result<bool, Eof> {
        let token = stream.pop()?;
        let is = token.kind == Kind::Other && token.text() == text;
        if !is {
            stream.unpop();
        }
        Ok(is)
    }

    let mut operands = vec![Condition::Open];
    let mut depth = 1_usize;
    while depth > 0 {
        let token = stream.pop()?;
        let operand = match token.kind {
            Kind::Whitespace | Kind::Comment | Kind::MultiComment => continue,
            Kind::Identifier => Condition::Name(defines.contains(&token.value())),
            Kind::LPar if depth < MAX_DEPTH => {
                depth += 1;
                Condition::Open
            },
            Kind::RPar => {
                depth -= 1;
                Condition::Close
            },
            Kind::Other => match token.text() {
                b"!" => Condition::Not,
                b"&" if next_is(stream, b"&")? => Condition::And,
                b"|" if next_is(stream, b"|")? => Condition::Or,
                b"-" if next_is(stream, b">")? => Condition::Implies,
                b"<" if next_is(stream, b"-")? && next_is(stream, b">")? => Condition::Equivalent,
                _ => return Ok(None),
            },
            Kind::Newline => {
                stream.unpop();
                return Ok(None);
            },
            _ => return Ok(None),
        };
        operands.push(operand);
    }
    Ok(Some(operands))
}

/// Evaluates the `ifdef_macro_expression` `operands`, or returns `None` if it is malformed.
///
/// The precedence of the operators is that of IEEE 1800 11.3.2: `!` binds most tightly, then `&&`,
/// then `||`, and then `->` and `<->`, which are right associative.
///
/// The evaluation is recursive only for parentheses, whose nesting [`condition_operands`] limits.
fn evaluate_condition(operands: &[Condition]) -> Option<bool> {
    /// A parser and evaluator of the operands.
    struct Evaluator<'a> {
        /// The operands and operators.
        operands: &'a [Condition],
        /// The index of the next operand or operator.
        position: usize,
    }

    impl Evaluator<'_> {
        /// Returns the next operand or operator without consuming it.
        fn peek(&self) -> Option<Condition> {
            self.operands.get(self.position).copied()
        }

        /// Evaluates `or { (-> | <->) or }`, with right-associative operators.
        fn implication(&mut self) -> Option<bool> {
            let mut values = vec![self.or()?];
            let mut operators = Vec::new();
            while let Some(operator @ (Condition::Implies | Condition::Equivalent)) = self.peek() {
                self.position += 1;
                operators.push(operator);
                values.push(self.or()?);
            }
            let mut value = values.pop()?;
            while let (Some(operator), Some(left)) = (operators.pop(), values.pop()) {
                value = if operator == Condition::Implies {
                    !left || value
                } else {
                    left == value
                };
            }
            Some(value)
        }

        /// Evaluates `and { || and }`.
        fn or(&mut self) -> Option<bool> {
            let mut value = self.and()?;
            while self.peek() == Some(Condition::Or) {
                self.position += 1;
                value |= self.and()?;
            }
            Some(value)
        }

        /// Evaluates `unary { && unary }`.
        fn and(&mut self) -> Option<bool> {
            let mut value = self.unary()?;
            while self.peek() == Some(Condition::And) {
                self.position += 1;
                value &= self.unary()?;
            }
            Some(value)
        }

        /// Evaluates `{ ! } ( name | ( implication ) )`.
        fn unary(&mut self) -> Option<bool> {
            let mut negate = false;
            while self.peek() == Some(Condition::Not) {
                self.position += 1;
                negate = !negate;
            }
            let operand = self.peek()?;
            self.position += 1;
            let value = match operand {
                Condition::Name(defined) => defined,
                Condition::Open => {
                    let value = self.implication()?;
                    if self.peek() != Some(Condition::Close) {
                        return None;
                    }
                    self.position += 1;
                    value
                },
                _ => return None,
            };
            Some(value != negate)
        }
    }

    let mut evaluator = Evaluator {
        operands,
        position: 0,
    };
    let value = evaluator.unary()?;
    (evaluator.position == operands.len()).then_some(value)
}

/// Skips a protected region, including the `` `pragma protect end_protected `` that ends it.
fn skip_protected_region(stream: &mut TokenStream) -> Result<(), Eof> {
    while !stream.eof() {
        stream.skip_while(&[Kind::Whitespace]);
        let token = stream.pop()?;
        if token.is_directive("pragma") {
            stream.skip_while(&[Kind::Whitespace]);
            if stream.pop()?.text() == b"protect" {
                stream.skip_while(&[Kind::Whitespace]);
                if stream.pop()?.text() == b"end_protected" {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

/// Removes `.` and `..` from `path` as far as possible, without accessing the file system.
///
/// This is how hydrolyze normalizes paths too.
fn normalize(path: &Utf8Path) -> Utf8PathBuf {
    let mut result = Utf8PathBuf::new();
    for component in path.components() {
        match component {
            Utf8Component::CurDir => {},
            Utf8Component::ParentDir => match result.components().next_back() {
                None | Some(Utf8Component::ParentDir) => result.push(".."),
                Some(Utf8Component::RootDir | Utf8Component::Prefix(_)) => {},
                Some(_) => {
                    result.pop();
                },
            },
            other => result.push(other),
        }
    }
    result
}
