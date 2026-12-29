// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Scanning SystemVerilog and Verilog files for design elements, references, and tests.
//!
//! This is a port of `vunit/parsing/verilog/` (`tokenizer.py`, `tokens.py`, `preprocess.py`, and
//! `parser.py`).
//! In this module and its submodules, *upstream* is this Python code of VUnit.
//!
//! Like upstream, the scanner doesn't parse the files.
//! It works in three steps:
//!
//! 1. The lexer in `tokenizer` splits the bytes of a file into tokens.
//! 2. The `preprocessor` handles macros, conditional compilation, and includes on these tokens.
//! 3. The *finders* in `parser` look for short token patterns, such as `module name`, or
//!    `name name` for an instance.
//!
//! The dependencies that it finds determine the compile order.
//! They don't have to be exact: hydrolyze itself orders the design units that are compiled
//! together, and reports the real errors.
//!
//! [`scan`] also returns two results that upstream's parser doesn't have:
//!
//! - the macros that are defined at the end of the file, because in a library that is one
//!   compilation unit, the next file starts with them
//! - the test markers of VUnit's testbenches, which upstream searches in `test/bench.py`
//!
//! Each submodule lists its other deviations from upstream.
//! The parse cache of upstream is replaced by `sources::sv_scan`.

mod parser;
mod preprocessor;
#[cfg(test)]
mod tests;
mod tokenizer;

use std::fmt;
use std::io;
use std::ops::Range;
use std::sync::Arc;

use camino::Utf8Path;
use camino::Utf8PathBuf;

pub use self::preprocessor::Defines;
use self::preprocessor::Preprocessor;
use self::preprocessor::Problem;
pub use self::tokenizer::KeywordSet;
use self::tokenizer::Source;
use crate::diagnostics;
use crate::diagnostics::LineIndex;
use crate::discovery;
use crate::discovery::TestScan;

/// The input of [`scan`].
#[derive(Debug, Clone, Copy)]
pub struct ScanInput<'a> {
    /// The path of the file, whose directory is also the first one that a quoted include searches.
    pub path: &'a Utf8Path,
    /// The contents of the file.
    pub contents: &'a [u8],
    /// The include directories, which are searched in order after the directory of the including
    /// file.
    pub include_dirs: &'a [Utf8PathBuf],
    /// The macros that are defined at the start of the file.
    ///
    /// These are the macros of the options or, in a library that is one compilation unit, those at
    /// the end of the previous file.
    pub defines: &'a Defines,
    /// The set of keywords that the file is scanned with.
    pub keywords: KeywordSet,
}

/// The design elements, references, and tests that were found in a SystemVerilog or Verilog file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SvDesignFile {
    /// The modules, macromodules, interfaces, programs, and primitives, without nested ones.
    pub definitions: Vec<SvDefinition>,
    /// The packages.
    pub packages: Vec<SvName>,
    /// The names of the imported packages in order, that is, `p` of `import p::…`.
    pub imports: Vec<String>,
    /// The names of the packages in other references in order, that is, `p` of `p::x`.
    pub package_references: Vec<String>,
    /// The names that are used like the definition of an instance or of an interface port, in
    /// order.
    ///
    /// These are `m` of `m name` and `m #`, and `i` of `i.modport name`.
    /// Such patterns also match other code, for example a variable whose type is a `typedef`.
    pub instances: Vec<String>,
    /// The `` `include `` directives in the order in which they are processed, including those in
    /// include files.
    pub includes: Vec<SvInclude>,
    /// The test markers of VUnit's SystemVerilog testbenches, found by `discovery::scan_sv_tests`.
    ///
    /// Like upstream, this considers only the file itself and not its include files.
    pub tests: TestScan,
}

/// A definition: a module, macromodule, interface, program, or primitive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvDefinition {
    /// The name.
    pub name: String,
    /// The kind of definition.
    pub kind: SvDefinitionKind,
    /// The parameters that are declared with the keyword `parameter` in the definition, in order.
    pub parameters: Vec<SvParameter>,
    /// The byte range of the name in the file.
    ///
    /// It is `None` if the name comes from an include file or a macro.
    pub name_range: Option<Range<usize>>,
    /// The lines and columns of [`name_range`](Self::name_range), which diagnostics need.
    pub name_location: Option<diagnostics::Range>,
}

/// A parameter of a [`SvDefinition`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvParameter {
    /// The name.
    pub name: String,
    /// Whether the parameter is declared exactly as `parameter string NAME`.
    ///
    /// This excludes declarations with other tokens before the name, and arrays, which have
    /// unpacked dimensions after the name.
    pub string: bool,
}

/// The kind of a [`SvDefinition`], by its keyword.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SvDefinitionKind {
    /// `module`
    Module,
    /// `macromodule`
    Macromodule,
    /// `interface`
    Interface,
    /// `program`
    Program,
    /// `primitive`
    Primitive,
}

impl fmt::Display for SvDefinitionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Module => "module",
            Self::Macromodule => "macromodule",
            Self::Interface => "interface",
            Self::Program => "program",
            Self::Primitive => "primitive",
        })
    }
}

/// The name of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvName {
    /// The name.
    pub name: String,
    /// The byte range of the name in the file.
    ///
    /// It is `None` if the name comes from an include file or a macro.
    pub name_range: Option<Range<usize>>,
    /// The lines and columns of [`name_range`](Self::name_range), which diagnostics need.
    pub name_location: Option<diagnostics::Range>,
}

/// An `` `include `` directive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvInclude {
    /// The file name in the directive, without quotes.
    pub spelling: String,
    /// The path of the include file, or `None` if it wasn't found.
    pub path: Option<Utf8PathBuf>,
}

/// Scans a SystemVerilog or Verilog file, and returns the results and the macros that are defined
/// at its end.
///
/// `file_reader` reads the include files.
/// A quoted `` `include `` tries the directory of the including file first, and then the include
/// directories of `input`.
/// The first file that `file_reader` can read is used.
///
/// Problems, such as a missing include file or a malformed directive, are only logged at debug
/// level.
pub fn scan(
    input: &ScanInput<'_>,
    file_reader: impl FnMut(&Utf8Path) -> io::Result<Arc<[u8]>>,
) -> (SvDesignFile, Defines) {
    let (design_file, defines, problems) = scan_with_problems(input, file_reader);
    for problem in problems {
        tracing::debug!(
            path = %input.path,
            location = problem.location.describe(),
            severity = ?problem.severity,
            "{}",
            problem.message
        );
    }
    (design_file, defines)
}

/// Works like [`scan`], but returns the problems instead of logging them.
fn scan_with_problems(
    input: &ScanInput<'_>,
    file_reader: impl FnMut(&Utf8Path) -> io::Result<Arc<[u8]>>,
) -> (SvDesignFile, Defines, Vec<Problem>) {
    let source = Arc::new(Source {
        path: Some(input.path.to_owned()),
        contents: Arc::from(input.contents),
    });
    let tokens = tokenizer::tokenize(&source, input.keywords, None);
    let mut preprocessor = Preprocessor::new(
        input.keywords,
        input.include_dirs,
        input.defines.clone(),
        file_reader,
    );
    let tokens = preprocessor.preprocess(tokens, &source);
    let Preprocessor {
        defines,
        included,
        mut problems,
        ..
    } = preprocessor;

    let tokens = parser::significant_tokens(tokens, input.keywords);
    let lines = LineIndex::new(input.contents);
    let mut design_file = SvDesignFile {
        definitions: parser::find_definitions(&tokens, &source),
        packages: parser::find_packages(&tokens, &source),
        imports: parser::find_imports(&tokens, &mut problems),
        package_references: parser::find_package_references(&tokens),
        instances: parser::find_instances(&tokens),
        includes: included,
        tests: discovery::scan_sv_tests(input.contents, &lines),
    };
    let names = design_file
        .definitions
        .iter_mut()
        .map(|definition| (&definition.name_range, &mut definition.name_location))
        .chain(
            design_file
                .packages
                .iter_mut()
                .map(|package| (&package.name_range, &mut package.name_location)),
        );
    for (range, location) in names {
        *location = range.clone().map(|range| lines.range(range));
    }
    (design_file, defines, problems)
}
