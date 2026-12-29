// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Regex-based extraction of design units and references from VHDL source files.
//!
//! This is a port of VUnit's `vhdl_parser.py`.
//! Like the original, it doesn't understand VHDL: it blanks out comments, lowercases the text, and
//! searches it with regular expressions.
//! [`VhdlDesignFile::parse`] is the entry point.
//! The port leaves out the enumeration, record, and array types of packages, because VUnit only
//! needs them to generate com codecs, which isn't supported.
//!
//! The parser doesn't know the directives of the conditional analysis.
//! Before it runs, `sources` therefore blanks out the directives and the text that they exclude;
//! see [`vhdl_conditional`](crate::vhdl_conditional).
//!
//! As in VUnit, source files are Latin-1 (`HDL_FILE_ENCODING`).
//! The regular expressions run on bytes with Unicode disabled, so all offsets are byte offsets.
//! `python_regex` expands `\w` and `\s` to the Latin-1 characters that Python matches for them.
//! Word boundaries (`\b`) still differ from Python, because they treat only ASCII characters as
//! word characters.
//!
//! The parser finds more than the original:
//!
//! - **Component instantiations:** generic and port maps may contain anything, such as extended
//!   identifiers, string literals, and operators, and the component's name may have up to two
//!   prefixes (`pkg.comp`, `lib.pkg.comp`).
//!   `lib.pkg.comp` also counts as a reference like `use lib.pkg.comp`.
//! - **Library clauses:** they determine the order in which the libraries are compiled.
//! - **Spelling:** references keep the name of the unit as it is written, because a SystemVerilog
//!   module or package that VHDL names is found by its case; see [`project`](crate::project).
//! - **Selected names:** a name `lib.pkg.x` outside a use clause is a reference, too; see
//!   [`ReferenceType::SelectedName`].
//! - **PSL verification units** (`vunit`, `vprop`, and `vmode`, PSL 7.2): the parser finds the
//!   units, the design units to which they are bound, and the references to them in inherit
//!   specifications and in the `use vunit` of configurations (LRM 7.3.4).
//!   A file that contains only verification units can therefore still be part of the files to
//!   compile.
//!   Units in `-- psl` comments aren't found, because comments are blanked out.

use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::bytes::Captures;
use regex::bytes::Regex;
use regex::bytes::RegexBuilder;
use rustc_hash::FxHashSet;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::diagnostics::LineIndex;
use crate::diagnostics::Range;
use crate::discovery;
use crate::discovery::TestScan;

#[cfg(test)]
mod tests;

/// The design units, references, and component instantiations found in a VHDL file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VhdlDesignFile {
    /// Entity declarations.
    pub entities: Vec<VhdlEntity>,
    /// Architecture bodies.
    pub architectures: Vec<VhdlArchitecture>,
    /// Package declarations and package instantiations at the start of a line.
    pub packages: Vec<VhdlPackage>,
    /// Package bodies.
    pub package_bodies: Vec<VhdlPackageBody>,
    /// Context declarations.
    pub contexts: Vec<VhdlContext>,
    /// Component instantiations, in source order.
    ///
    /// Only instantiations with a generic or port map, or with the `component` keyword, are found.
    pub component_instantiations: Vec<VhdlComponentInstantiation>,
    /// Component declarations, in source order.
    pub component_declarations: Vec<VhdlComponentDeclaration>,
    /// Configuration declarations.
    pub configurations: Vec<VhdlConfiguration>,
    /// PSL verification units: `vunit`, `vprop`, and `vmode`.
    pub verification_units: Vec<VhdlVerificationUnit>,
    /// References to other design units.
    pub references: Vec<VhdlReference>,
    /// The lowercase names of the libraries that library clauses name, including `work`.
    ///
    /// They are in source order and have no duplicates.
    pub library_clauses: Vec<String>,
    /// Test markers, for test discovery if the file contains a testbench architecture.
    pub tests: TestScan,
}

/// An entity declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VhdlEntity {
    /// The lowercase entity name.
    pub identifier: String,
    /// The entity name in the case it is declared with.
    pub declared_name: String,
    /// The location of the name.
    pub range: Range,
    /// The constant generics, without type, package, and subprogram generics.
    pub generics: Vec<VhdlInterfaceElement>,
    /// Ports.
    pub ports: Vec<VhdlInterfaceElement>,
}

/// A design unit that is known by its name alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VhdlNamedUnit {
    /// The lowercase name; for a package body, the name of its package.
    pub identifier: String,
    /// The name in the case it is declared with, including the backslashes of an extended
    /// identifier.
    pub declared_name: String,
    /// The location of the name.
    pub range: Range,
}

/// A design unit that belongs to an entity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VhdlEntityUnit {
    /// The lowercase name of the unit.
    pub identifier: String,
    /// The lowercase name of the entity.
    pub entity: String,
    /// The location of the unit's name.
    pub range: Range,
}

/// An architecture body.
pub type VhdlArchitecture = VhdlEntityUnit;

/// A package declaration or package instantiation.
pub type VhdlPackage = VhdlNamedUnit;

/// A package body.
pub type VhdlPackageBody = VhdlNamedUnit;

/// A context declaration.
pub type VhdlContext = VhdlNamedUnit;

/// A configuration declaration of an entity.
pub type VhdlConfiguration = VhdlEntityUnit;

/// The type of a PSL verification unit (PSL 7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VhdlVunitKind {
    /// `vunit`.
    Vunit,
    /// `vprop`.
    Vprop,
    /// `vmode`.
    Vmode,
}

/// A PSL verification unit: `vunit`, `vprop`, or `vmode`.
///
/// Its inherit specifications are [`ReferenceType::VerificationUnit`] references of the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VhdlVerificationUnit {
    /// The type of the unit.
    pub kind: VhdlVunitKind,
    /// The lowercase name, which is `default` for the default verification unit.
    pub identifier: String,
    /// The name in the case it is declared with, including the backslashes of an extended
    /// identifier.
    pub declared_name: String,
    /// The location of the name.
    pub range: Range,
    /// The design unit to which the unit's header binds it, if any.
    pub binding: Option<VhdlVunitBinding>,
}

/// The design unit to which a verification unit is bound.
///
/// A binding can name an instance by its path.
/// Only the entity at the root of the path and its architecture are kept, without the labels of the
/// instances.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VhdlVunitBinding {
    /// The lowercase library of the entity, possibly `work`.
    ///
    /// `None` stands for the library of the verification unit.
    /// Without an architecture, `x.e` can mean two things.
    /// It is the entity `e` of the library `x` if `x` is `work` or a library clause of the file
    /// names it.
    /// Otherwise, it is the instance `e` in the entity `x`.
    /// hydrolyze reads such names in the same way.
    pub library: Option<String>,
    /// The lowercase entity name.
    pub entity: String,
    /// The entity name as written, including the backslashes of an extended identifier.
    pub spelling: String,
    /// The lowercase architecture name, if given.
    pub architecture: Option<String>,
}

/// A component instantiation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VhdlComponentInstantiation {
    /// The lowercase simple name of the component.
    pub component: String,
    /// For `lib.pkg.comp`, the lowercase library name, possibly `work`.
    pub library: Option<String>,
    /// For `pkg.comp` and `lib.pkg.comp`, the lowercase package name.
    pub package: Option<String>,
}

/// A component declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VhdlComponentDeclaration {
    /// The lowercase name.
    pub identifier: String,
    /// The name in the case it is declared with, including the backslashes of an extended
    /// identifier.
    pub declared_name: String,
}

/// A generic or port of an entity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VhdlInterfaceElement {
    /// The lowercase name, or the list of names if the element declares several.
    pub identifier: String,
    /// The mode (`in`, `out`, …), if given, or `view` for a mode view indication of VHDL-2019.
    pub mode: Option<String>,
    /// The subtype indication.
    ///
    /// For a mode view indication without a subtype, this is the name of the view.
    /// For an unspecified type of VHDL-2019, it is the text from `type` on.
    pub subtype_indication: VhdlSubtypeIndication,
    /// The default value, if given.
    pub init_value: Option<String>,
}

/// The subtype indication of an interface element.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VhdlSubtypeIndication {
    /// The full subtype indication.
    pub code: String,
    /// The type mark.
    pub type_mark: String,
    /// The parenthesized constraint following the type mark, if any.
    pub constraint: Option<String>,
    /// Whether the type mark is `std_logic_vector`.
    pub array_type: bool,
}

/// The kind of a [`VhdlReference`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceType {
    /// A `use` clause, a package instantiation, or the prefix of a `lib.pkg.comp` component
    /// instantiation.
    Package,
    /// A context reference.
    Context,
    /// A direct entity instantiation or an entity aspect.
    Entity,
    /// A configuration aspect.
    Configuration,
    /// A PSL verification unit that an inherit specification or the `use vunit` of a configuration
    /// names.
    ///
    /// A name without a library refers to the library `work`.
    VerificationUnit,
    /// The prefix `lib.pkg` of a selected name `lib.pkg.x` outside a use clause.
    ///
    /// `lib` is `work` or a library that a library clause of the file names.
    /// Unlike a use clause, a selected name doesn't make a library visible.
    /// It may also not refer to a design unit at all, but to an element of a record object that has
    /// the name of a library.
    SelectedName,
}

/// A reference to a design unit in a library.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct VhdlReference {
    /// The kind of reference.
    pub reference_type: ReferenceType,
    /// The lowercase library name, possibly `work`.
    pub library: String,
    /// The lowercase name of the referenced primary unit.
    pub design_unit: String,
    /// The name selected within the unit (`all`, an architecture, a package item), if any.
    pub name_within: Option<String>,
    /// The name of the referenced primary unit as written, including the backslashes of an extended
    /// identifier.
    ///
    /// For a reference that the parser derives from a component instantiation, this is
    /// [`design_unit`](Self::design_unit).
    pub spelling: String,
}

impl VhdlReference {
    /// Creates a reference whose [spelling](Self::spelling) is `design_unit`.
    pub fn new(
        reference_type: ReferenceType,
        library: &str,
        design_unit: &str,
        name_within: Option<&str>,
    ) -> Self {
        Self {
            reference_type,
            library: library.to_owned(),
            design_unit: design_unit.to_owned(),
            name_within: name_within.map(str::to_owned),
            spelling: design_unit.to_owned(),
        }
    }

    /// Returns the reference with the spelling `spelling`.
    #[must_use]
    pub fn with_spelling(mut self, spelling: String) -> Self {
        self.spelling = spelling;
        self
    }

    /// Whether this references an entity.
    pub fn is_entity_reference(&self) -> bool {
        self.reference_type == ReferenceType::Entity
    }

    /// Whether this references a package, either directly or with a selected name.
    pub const fn is_package_reference(&self) -> bool {
        matches!(
            self.reference_type,
            ReferenceType::Package | ReferenceType::SelectedName
        )
    }

    /// Whether this references all names within the unit (`.all`).
    pub fn references_all_names_within(&self) -> bool {
        self.name_within.as_deref() == Some("all")
    }
}

/// The file can't be parsed.
///
/// As in VUnit, such a file has no design units.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[error("{0}")]
pub struct ParseError(String);

/// The version of the parser output.
///
/// Persistent parse caches with another version are discarded, so increment it whenever the
/// parser's results change.
pub const PARSER_VERSION: u32 = 7;

impl VhdlDesignFile {
    /// Parses the raw (Latin-1) contents of a VHDL file.
    ///
    /// # Errors
    ///
    /// Fails like VUnit does, for example on an unbalanced generic or port clause.
    pub fn parse(source: &[u8]) -> Result<Self, ParseError> {
        let mut code = remove_comments(source);
        let lines = LineIndex::new(source);
        let tests = discovery::scan_tests(source, &code, &lines);
        lowercase_latin1(&mut code);
        let range = |captures: &Captures<'_>, group: &str| -> Range {
            lines.range(captures.name(group).map_or(0..0, |found| found.range()))
        };

        let mut entities = Vec::new();
        for captures in ENTITY_START_RE.captures_iter(&code) {
            let start = captures.get_match().start();
            let identifier = group_bytes(&captures, "id");
            let sub_code = &code[start..];
            if let Some(end) = entity_end_re(identifier).find(sub_code) {
                let entity_code = &sub_code[..end.end()];
                let id_span = captures.name("id").map_or(0..0, |found| found.range());
                entities.push(VhdlEntity {
                    identifier: latin1(identifier),
                    declared_name: latin1(&source[id_span]),
                    range: range(&captures, "id"),
                    generics: find_generic_clause(entity_code)?,
                    ports: find_port_clause(entity_code)?,
                });
            }
        }

        let architectures = ARCHITECTURE_RE
            .captures_iter(&code)
            .map(|captures| VhdlArchitecture {
                identifier: group(&captures, "id"),
                entity: group(&captures, "entity_id"),
                range: range(&captures, "id"),
            })
            .collect();

        let mut packages = Vec::new();
        for captures in PACKAGE_START_RE.captures_iter(&code) {
            let start = captures.get_match().start();
            let identifier = group_bytes(&captures, "id");
            if package_end_re(identifier).is_match(&code[start..]) {
                packages.push(VhdlPackage {
                    identifier: latin1(identifier),
                    declared_name: spelling(source, &captures, "id"),
                    range: range(&captures, "id"),
                });
            }
        }
        packages.extend(
            PACKAGE_INSTANCE_DECLARATION_RE
                .captures_iter(&code)
                .map(|captures| VhdlPackage {
                    identifier: group(&captures, "new_name"),
                    declared_name: spelling(source, &captures, "new_name"),
                    range: range(&captures, "new_name"),
                }),
        );

        let package_bodies = PACKAGE_BODY_RE
            .captures_iter(&code)
            .map(|captures| VhdlPackageBody {
                identifier: group(&captures, "package"),
                declared_name: spelling(source, &captures, "package"),
                range: range(&captures, "package"),
            })
            .collect();

        let contexts = CONTEXT_START_RE
            .captures_iter(&code)
            .map(|captures| VhdlContext {
                identifier: group(&captures, "id"),
                declared_name: spelling(source, &captures, "id"),
                range: range(&captures, "id"),
            })
            .collect();

        let component_instantiations = find_component_instantiations(&code);

        let configurations = CONFIGURATION_RE
            .captures_iter(&code)
            .map(|captures| VhdlConfiguration {
                identifier: group(&captures, "id"),
                entity: group(&captures, "entity_id"),
                range: range(&captures, "id"),
            })
            .collect();

        let mut references = find_references(&code, source);
        references.extend(component_package_references(&component_instantiations));
        let library_clauses = find_library_clauses(&code);
        let (component_declarations, selected_names) =
            find_declarations_and_selected_names(&code, source, &library_clauses, &references);
        references.extend(selected_names);
        let verification_units =
            find_verification_units(&code, source, &lines, &library_clauses, &mut references);

        Ok(Self {
            entities,
            architectures,
            packages,
            package_bodies,
            contexts,
            component_instantiations,
            component_declarations,
            configurations,
            verification_units,
            references,
            library_clauses,
            tests,
        })
    }
}

/// Python's `\w` for Latin-1 text, as the body of a character class.
const WORD_CLASS: &str = r"0-9A-Za-z_\xAA\xB2\xB3\xB5\xB9\xBA\xBC-\xBE\xC0-\xD6\xD8-\xF6\xF8-\xFF";

/// Python's `\s` for Latin-1 text, as the body of a character class.
const SPACE_CLASS: &str = r"\t\n\x0B\x0C\r \x1C-\x1F\x85\xA0";

/// A VHDL identifier, either basic or extended.
///
/// A basic identifier starts with a Latin-1 letter.
/// Backslashes inside an extended identifier are doubled.
const ID_PATTERN: &str = r"[A-Za-z\xC0-\xD6\xD8-\xF6\xF8-\xFF]\w*|\\(?:[^\n\r\\]|\\\\)+\\";

const PACKAGE_INSTANCE_PATTERN: &str =
    r"\bpackage\s+(?P<new_name><ID>)\s+is\s+new\s+(?P<lib><ID>)\.(?P<name><ID>)";

#[derive(Clone, Copy)]
pub(crate) struct Flags {
    pub(crate) multi_line: bool,
    pub(crate) dot_all: bool,
}

pub(crate) const NO_FLAGS: Flags = Flags {
    multi_line: false,
    dot_all: false,
};
const MULTILINE: Flags = Flags {
    multi_line: true,
    dot_all: false,
};
const MULTILINE_DOTALL: Flags = Flags {
    multi_line: true,
    dot_all: true,
};

/// Compiles a Python regular expression.
///
/// `<ID>` stands for [`ID_PATTERN`], and `\w` and `\s` match the same Latin-1 characters as in
/// Python.
/// All expressions are case-insensitive, as in VUnit.
#[expect(
    clippy::unwrap_used,
    reason = "the patterns are constants; a broken one fails every test"
)]
pub(crate) fn python_regex(pattern: &str, flags: Flags) -> Regex {
    let pattern = translate_python_classes(&pattern.replace("<ID>", ID_PATTERN));
    RegexBuilder::new(&pattern)
        .unicode(false)
        .case_insensitive(true)
        .multi_line(flags.multi_line)
        .dot_matches_new_line(flags.dot_all)
        .build()
        .unwrap()
}

/// Replaces `\w` and `\s` with explicit Latin-1 classes, inside and outside character classes.
fn translate_python_classes(pattern: &str) -> String {
    let mut translated = String::with_capacity(pattern.len() * 2);
    let mut in_class = false;
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                let Some(escaped) = chars.next() else {
                    translated.push('\\');
                    break;
                };
                let class = match escaped {
                    'w' => WORD_CLASS,
                    's' => SPACE_CLASS,
                    _ => {
                        translated.push('\\');
                        translated.push(escaped);
                        continue;
                    },
                };
                if in_class {
                    translated.push_str(class);
                } else {
                    translated.push('[');
                    translated.push_str(class);
                    translated.push(']');
                }
            },
            '[' if !in_class => {
                in_class = true;
                translated.push('[');
            },
            ']' if in_class => {
                in_class = false;
                translated.push(']');
            },
            _ => translated.push(ch),
        }
    }
    translated
}

/// Escapes Latin-1 bytes for use in a pattern compiled by [`python_regex`].
fn escape_bytes(bytes: &[u8]) -> String {
    let mut escaped = String::new();
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || byte == b'_' {
            escaped.push(char::from(byte));
        } else {
            write!(escaped, r"\x{byte:02X}").expect("writing to a String succeeds");
        }
    }
    escaped
}

static COMMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r#"(?:(?:"[^"]*")|(--[^\n]*))"#, MULTILINE));

/// The component name of an instantiation, with up to two prefixes.
const COMPONENT_NAME_PATTERN: &str = r"(?:<ID>)(?:\.(?:<ID>)){0,2}";

/// A component instantiation with a generic or port map, up to the map's opening parenthesis.
///
/// The expression doesn't match the map itself, so that extended identifiers, string literals, or
/// operators in the map can't hide the instantiation.
///
/// An incremental binding indication of a configuration looks like an instantiation, for example
/// `for u1, u2 : comp port map (` (IEEE 1076-2008 §7.3.2.1).
/// The expression includes the `for` and the list of instances so that
/// [`parse_component_instantiation`] recognizes and drops such a match.
///
/// There are no capture groups, because resolving them takes five times as long as the search
/// itself in large netlists.
/// [`parse_component_instantiation`] splits the match instead.
static COMPONENT_WITH_MAP_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_regex(
        &format!(
            r"(?:\bfor\s+(?:(?:<ID>)\s*,\s*)*)?(?:<ID>)\s*:\s*(?:component\b\s*)?{COMPONENT_NAME_PATTERN}\s*(?:generic|port)\s+map\s*\("
        ),
        NO_FLAGS,
    )
});

/// A component instantiation without maps.
///
/// It needs the `component` keyword, because `label : comp;` looks like an object declaration.
static COMPONENT_WITHOUT_MAP_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_regex(
        &format!(r"(?:<ID>)\s*:\s*component\b\s*{COMPONENT_NAME_PATTERN}\s*;"),
        NO_FLAGS,
    )
});

static PACKAGE_BODY_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_regex(
        r"\bpackage\s+body\s+(?P<package><ID>)\s+is",
        MULTILINE_DOTALL,
    )
});

static CONFIGURATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_regex(
        r"\bconfiguration\s+(?P<id><ID>)\s+of\s+(?P<entity_id><ID>)\s+is",
        MULTILINE,
    )
});

static ARCHITECTURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_regex(
        r"\barchitecture\s+(?P<id><ID>)\s+of\s+(?P<entity_id><ID>)\s+is",
        MULTILINE,
    )
});

static PACKAGE_START_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"\bpackage\s+(?P<id><ID>)\s+is", MULTILINE));

/// Package instantiations at the start of a line.
///
/// An indented one is probably nested in another declarative region, so it is skipped.
static PACKAGE_INSTANCE_DECLARATION_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(&format!("^{PACKAGE_INSTANCE_PATTERN}"), MULTILINE));

fn package_end_re(identifier: &[u8]) -> Regex {
    python_regex(
        &format!(
            r"\bend(\s+package)?(\s+{})?[\s]*;",
            escape_bytes(identifier)
        ),
        MULTILINE,
    )
}

static ENTITY_START_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"\bentity\s+(?P<id><ID>)\s+is", MULTILINE));

fn entity_end_re(identifier: &[u8]) -> Regex {
    python_regex(
        &format!(
            r"\bend[\s]*(entity)?[\s]*({})?[\s]*;",
            escape_bytes(identifier)
        ),
        MULTILINE,
    )
}

static GENERIC_CLAUSE_START_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"\bgeneric[\s]*\(", MULTILINE));

static PORT_CLAUSE_START_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"^[\s]*port[\s]*\(", MULTILINE));

static LEADING_SEMICOLON_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"\A[\s]*;", MULTILINE));

static PACKAGE_GENERIC_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"\A\s*package\s+", MULTILINE));

static TYPE_GENERIC_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"\A\s*type\s+", MULTILINE));

static FUNCTION_GENERIC_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"\A\s*(impure\s+)?(function|procedure)\s+", MULTILINE));

static SIGNAL_KEYWORD_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"\bsignal\b", MULTILINE));

static CONSTANT_KEYWORD_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"\bconstant\b", MULTILINE));

static SUBTYPE_INDICATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_regex(
        r"\A[\s]*(?P<type_mark><ID>)[\s]*(?P<constraint>\(.*\))?",
        MULTILINE,
    )
});

/// A mode view indication (IEEE 1076-2019 6.5.2): `view v`, `view v of t`, or `view (v) of t`.
///
/// In VHDL-2008, `view` can also be the name of a type, as in `view (3 downto 0)`, which doesn't
/// match.
static MODE_VIEW_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_regex(
        concat!(
            r"\Aview\b\s*(?:",
            r"\([^()]*(?:\([^()]*\)[^()]*)*\)\s*of\b(?P<array_subtype>.*)",
            r"|(?P<view>(?:<ID>)(?:\s*\.\s*(?:<ID>))*)\s*(?:\bof\b(?P<subtype>.*))?\z)",
        ),
        MULTILINE_DOTALL,
    )
});

static CONTEXT_START_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"\bcontext\s+(?P<id><ID>)\s+is", MULTILINE));

static USES_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_regex(
        r"\b(?P<use_type>use|context)\s+(?P<id>(?:<ID>)(\.(?:<ID>)){1,2})(?P<extra>(\s*,\s*(?:<ID>)(\.(?:<ID>)){1,2})*)\s*;",
        MULTILINE,
    )
});

static LIBRARY_CLAUSE_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_regex(
        r"\blibrary\s+(?P<ids>(?:<ID>)(?:\s*,\s*(?:<ID>))*)\s*;",
        MULTILINE,
    )
});

static ENTITY_REFERENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_regex(
        r"\bentity\s+(?P<lib><ID>)\.(?P<ent><ID>)\s*(\((?P<arch><ID>)\))?",
        MULTILINE,
    )
});

static CONFIGURATION_REFERENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(r"\bconfiguration\s+(?P<lib><ID>)\.(?P<cfg><ID>)", MULTILINE));

static PACKAGE_INSTANCE_REFERENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| python_regex(PACKAGE_INSTANCE_PATTERN, MULTILINE));

/// The start of a verification unit, up to the parenthesis of its context specification or the
/// brace of its items.
static VERIFICATION_UNIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_regex(
        r"\b(?P<kind>vunit|vprop|vmode)\s+(?P<id><ID>)\s*(?P<open>[({])",
        MULTILINE,
    )
});

/// A verification unit binding indication of a configuration (LRM 7.3.4).
///
/// [`unit_names`] splits its list of names.
static USE_VUNIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    python_regex(
        r"\buse\s+vunit\s+(?P<names>(?:<ID>)(?:\.(?:<ID>))?(?:\s*,\s*(?:<ID>)(?:\.(?:<ID>))?)*)\s*;",
        MULTILINE,
    )
});

/// Replaces comments with spaces, so that offsets stay the same.
///
/// A `--` inside a string literal doesn't start a comment.
/// Delimited comments (`/* … */`) aren't recognized and stay.
pub fn remove_comments(code: &[u8]) -> Vec<u8> {
    let mut result = code.to_vec();
    for captures in COMMENT_RE.captures_iter(code) {
        if let Some(comment) = captures.get(1) {
            result[comment.range()].fill(b' ');
        }
    }
    result
}

/// Lowercases Latin-1 text like Python's `str.lower()`.
fn lowercase_latin1(code: &mut [u8]) {
    for byte in code {
        if byte.is_ascii_uppercase() || ((0xC0..=0xDE).contains(byte) && *byte != 0xD7) {
            *byte += 0x20;
        }
    }
}

/// Decodes Latin-1 bytes.
pub(crate) fn latin1(bytes: &[u8]) -> String {
    bytes.iter().copied().map(char::from).collect()
}

fn group_bytes<'code>(captures: &Captures<'code>, name: &str) -> &'code [u8] {
    captures.name(name).map_or(&[], |found| found.as_bytes())
}

fn group(captures: &Captures<'_>, name: &str) -> String {
    latin1(group_bytes(captures, name))
}

fn optional_group(captures: &Captures<'_>, name: &str) -> Option<String> {
    captures.name(name).map(|found| latin1(found.as_bytes()))
}

/// Returns the text of the group `name` in the case in which it is written in `source`.
///
/// `captures` must be a match on the lowercased code, which has the same offsets as `source`.
fn spelling(source: &[u8], captures: &Captures<'_>, name: &str) -> String {
    captures
        .name(name)
        .map_or_else(String::new, |found| latin1(&source[found.range()]))
}

/// Returns the text of `part` in the case in which it is written in `source`.
///
/// `part` must be a slice of `code`, which has the same offsets as `source`.
fn spelling_of(source: &[u8], code: &[u8], part: &[u8]) -> String {
    let start = part.as_ptr().addr() - code.as_ptr().addr();
    latin1(&source[start..start + part.len()])
}

/// Python's `\w` for Latin-1 text, like [`WORD_CLASS`].
const fn is_python_word(byte: u8) -> bool {
    matches!(
        byte,
        b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
            | b'_'
            | 0xAA
            | 0xB2
            | 0xB3
            | 0xB5
            | 0xB9
            | 0xBA
            | 0xBC..=0xBE
            | 0xC0..=0xD6
            | 0xD8..=0xF6
            | 0xF8..=0xFF
    )
}

/// Whitespace as Python's `str.strip()` and `str.split()` see it in Latin-1 text.
const fn is_python_space(byte: u8) -> bool {
    matches!(
        byte,
        b'\t' | b'\n' | 0x0B | 0x0C | b'\r' | 0x1C..=0x1F | b' ' | 0x85 | 0xA0
    )
}

fn python_strip(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|&byte| !is_python_space(byte))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|&byte| !is_python_space(byte))
        .map_or(start, |last| last + 1);
    &bytes[start..end]
}

/// Python's `bytes.find(needle)`.
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Python's `bytes.split(separator)` for a non-empty separator.
fn split_subslice<'text>(text: &'text [u8], separator: &[u8]) -> Vec<&'text [u8]> {
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(index) = find_subslice(rest, separator) {
        parts.push(&rest[..index]);
        rest = &rest[index + separator.len()..];
    }
    parts.push(rest);
    parts
}

/// Returns the offset just past the parenthesis that closes an already opened one.
fn find_closing_parenthesis(code: &[u8]) -> Result<usize, ParseError> {
    let mut count = 1_usize;
    for (index, &byte) in code.iter().enumerate() {
        match byte {
            b'(' => count += 1,
            b')' => count -= 1,
            _ => continue,
        }
        if count == 0 {
            return Ok(index + 1);
        }
    }
    Err(ParseError(
        "failed to find the closing parenthesis of a generic or port clause".to_owned(),
    ))
}

/// Returns the generic or port clause that `start` finds, up to and including its semicolon.
///
/// `start` must match up to the opening parenthesis of the clause.
/// The result is `None` if there is no clause, or if no semicolon follows its closing parenthesis.
fn find_interface_clause<'code>(
    code: &'code [u8],
    start: &Regex,
) -> Result<Option<&'code [u8]>, ParseError> {
    let Some(clause_start) = start.find(code) else {
        return Ok(None);
    };
    let closing = clause_start.end() + find_closing_parenthesis(&code[clause_start.end()..])?;
    Ok(LEADING_SEMICOLON_RE
        .find(&code[closing..])
        .map(|semicolon| &code[clause_start.start()..closing + semicolon.end()]))
}

/// The text between the first `(` and the last `)` of an interface clause.
fn interface_list(clause: &[u8]) -> &[u8] {
    let start = clause
        .iter()
        .position(|&byte| byte == b'(')
        .map_or(0, |index| index + 1);
    // VUnit takes the position from Python's `rfind`, which is -1 if there is no `)`.
    // As the end of a slice, -1 drops the last character.
    let end = clause
        .iter()
        .rposition(|&byte| byte == b')')
        .unwrap_or_else(|| clause.len().saturating_sub(1));
    clause.get(start..end).unwrap_or_default()
}

fn find_generic_clause(code: &[u8]) -> Result<Vec<VhdlInterfaceElement>, ParseError> {
    let Some(clause) = find_interface_clause(code, &GENERIC_CLAUSE_START_RE)? else {
        return Ok(Vec::new());
    };
    let mut generics = Vec::new();
    for element in split_not_in_parentheses(interface_list(clause), b';') {
        if python_strip(element).is_empty()
            || PACKAGE_GENERIC_RE.is_match(element)
            || TYPE_GENERIC_RE.is_match(element)
            || FUNCTION_GENERIC_RE.is_match(element)
        {
            continue;
        }
        generics.push(parse_interface_element(element, false, true)?);
    }
    Ok(generics)
}

fn find_port_clause(code: &[u8]) -> Result<Vec<VhdlInterfaceElement>, ParseError> {
    let Some(clause) = find_interface_clause(code, &PORT_CLAUSE_START_RE)? else {
        return Ok(Vec::new());
    };
    interface_list(clause)
        .split(|&byte| byte == b';')
        .filter(|element| !python_strip(element).is_empty())
        .map(|element| parse_interface_element(element, true, false))
        .collect()
}

/// Splits at `separator`, but not inside parentheses or string literals.
fn split_not_in_parentheses(text: &[u8], separator: u8) -> Vec<&[u8]> {
    let mut parts = Vec::new();
    let mut depth = 0_i64;
    let mut quoted = false;
    let mut escaped = false;
    let mut part_start = 0;
    for (index, &byte) in text.iter().enumerate() {
        if byte == b'"' && !escaped {
            if text.get(index + 1) == Some(&b'"') {
                escaped = true;
            } else {
                quoted = !quoted;
            }
        } else {
            escaped = false;
        }

        match byte {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {},
        }

        if byte == separator && depth == 0 && !quoted {
            parts.push(&text[part_start..index]);
            part_start = index + 1;
        }
    }
    if part_start < text.len() {
        parts.push(&text[part_start..]);
    }
    parts
}

fn parse_interface_element(
    code: &[u8],
    is_signal: bool,
    is_constant: bool,
) -> Result<VhdlInterfaceElement, ParseError> {
    let mut code = code.to_vec();
    if is_signal {
        code = SIGNAL_KEYWORD_RE.replace_all(&code, &b""[..]).into_owned();
    }
    if is_constant {
        code = CONSTANT_KEYWORD_RE
            .replace_all(&code, &b""[..])
            .into_owned();
    }
    let error = || {
        ParseError(format!(
            "failed to parse interface element '{}'",
            latin1(python_strip(&code))
        ))
    };

    let colon_parts: Vec<&[u8]> = code.split(|&byte| byte == b':').collect();
    let identifier = latin1(python_strip(colon_parts[0]));
    let after_colon = python_strip(colon_parts.get(1).ok_or_else(error)?);

    // Python's `after_colon.split(None, 1)`.
    let first_end = after_colon
        .iter()
        .position(|&byte| is_python_space(byte))
        .unwrap_or(after_colon.len());
    let first = &after_colon[..first_end];
    if first.is_empty() {
        return Err(error());
    }
    let rest = python_strip(&after_colon[first_end..]);

    let (mode, subtype_code) = if let Some(view) = MODE_VIEW_RE.captures(after_colon) {
        let subtype = view
            .name("array_subtype")
            .or_else(|| view.name("subtype"))
            .or_else(|| view.name("view"));
        let subtype = subtype.map_or(rest, |found| python_strip(found.as_bytes()));
        (Some("view".to_owned()), subtype)
    } else if is_mode(first) {
        if rest.is_empty() {
            return Err(error());
        }
        (Some(latin1(first)), rest)
    } else {
        (None, after_colon)
    };
    let subtype_indication = parse_subtype_indication(subtype_code).ok_or_else(error)?;

    let init_value = split_subslice(&code, b":=")
        .get(1)
        .map(|value| latin1(python_strip(value)));

    Ok(VhdlInterfaceElement {
        identifier,
        mode,
        subtype_indication,
        init_value,
    })
}

const fn is_mode(code: &[u8]) -> bool {
    matches!(code, b"in" | b"out" | b"inout" | b"buffer" | b"linkage")
}

fn parse_subtype_indication(code: &[u8]) -> Option<VhdlSubtypeIndication> {
    let captures = SUBTYPE_INDICATION_RE.captures(code)?;
    let type_mark = group(&captures, "type_mark");
    let array_type = type_mark == "std_logic_vector";
    Some(VhdlSubtypeIndication {
        code: latin1(code),
        type_mark,
        constraint: optional_group(&captures, "constraint"),
        array_type,
    })
}

/// Finds the component instantiations, in source order.
fn find_component_instantiations(code: &[u8]) -> Vec<VhdlComponentInstantiation> {
    let mut found: Vec<(usize, &[u8], bool)> = COMPONENT_WITH_MAP_RE
        .find_iter(code)
        .map(|found| (found.start(), found.as_bytes(), false))
        .chain(
            COMPONENT_WITHOUT_MAP_RE
                .find_iter(code)
                .map(|found| (found.start(), found.as_bytes(), true)),
        )
        .collect();
    found.sort_by_key(|&(start, _, _)| start);
    found
        .into_iter()
        .filter_map(|(_, matched, keyword)| parse_component_instantiation(matched, keyword))
        .collect()
}

/// Compiles a regular expression for the lowercased code.
///
/// Unlike [`python_regex`], the expression is case-sensitive, which makes the search faster.
#[expect(
    clippy::unwrap_used,
    reason = "the patterns are built from constants and escaped names; a broken one fails every \
              test"
)]
fn lowercase_regex(pattern: &str) -> Regex {
    let pattern = translate_python_classes(&pattern.replace("<ID>", ID_PATTERN));
    RegexBuilder::new(&pattern).unicode(false).build().unwrap()
}

/// Splits a match of [`COMPONENT_WITH_MAP_RE`] or [`COMPONENT_WITHOUT_MAP_RE`].
///
/// The result is `None` for a match that starts with the reserved word `for`, because it belongs to
/// a configuration specification or a component configuration.
///
/// `keyword` says whether the match certainly contains the `component` keyword.
/// Otherwise, a leading `component` is the keyword only if a name and a map follow it, as in the
/// regular expression.
fn parse_component_instantiation(
    matched: &[u8],
    keyword: bool,
) -> Option<VhdlComponentInstantiation> {
    let label_end = identifier_end(matched, 0)?;
    if &matched[..label_end] == b"for" {
        return None;
    }
    let colon = skip_python_space(matched, label_end);
    let name_start = skip_python_space(matched, colon + 1);
    let mut names = dotted_name(matched, name_start);
    if let [(start, end)] = names[..]
        && &matched[start..end] == b"component"
    {
        let after_keyword = dotted_name(matched, skip_python_space(matched, end));
        let map_follows = after_keyword
            .last()
            .map(|&(_, name_end)| &matched[skip_python_space(matched, name_end)..])
            .is_some_and(|rest| rest.starts_with(b"generic") || rest.starts_with(b"port"));
        if keyword || map_follows {
            names = after_keyword;
        }
    }
    let name = |index: usize| -> Option<String> {
        names
            .get(index)
            .map(|&(start, end)| latin1(&matched[start..end]))
    };
    let (library, package, component) = match names.len() {
        1 => (None, None, name(0)?),
        2 => (None, name(0), name(1)?),
        3 => (name(0), name(1), name(2)?),
        _ => return None,
    };
    Some(VhdlComponentInstantiation {
        component,
        library,
        package,
    })
}

/// Returns the spans of the identifiers of a dotted name that starts at `start`.
fn dotted_name(code: &[u8], start: usize) -> Vec<(usize, usize)> {
    let mut names = Vec::new();
    let mut position = start;
    while let Some(end) = identifier_end(code, position) {
        names.push((position, end));
        if code.get(end) != Some(&b'.') {
            break;
        }
        position = end + 1;
    }
    names
}

/// Returns the end of the identifier that starts at `start`, if there is one.
///
/// TODO: Accept all identifiers of [`ID_PATTERN`].
/// A basic identifier that starts with a letter outside ASCII isn't found, and an extended
/// identifier ends at its first doubled backslash.
fn identifier_end(code: &[u8], start: usize) -> Option<usize> {
    match *code.get(start)? {
        b'\\' => {
            let length = code[start + 1..]
                .iter()
                .position(|&byte| matches!(byte, b'\\' | b'\n' | b'\r'))?;
            (length > 0 && code[start + 1 + length] == b'\\').then_some(start + length + 2)
        },
        first if first.is_ascii_alphabetic() => Some(
            code[start..]
                .iter()
                .position(|&byte| !is_python_word(byte))
                .map_or(code.len(), |length| start + length),
        ),
        _ => None,
    }
}

/// Returns the offset of the first non-whitespace byte at or after `start`.
fn skip_python_space(code: &[u8], start: usize) -> usize {
    code[start.min(code.len())..]
        .iter()
        .position(|&byte| !is_python_space(byte))
        .map_or(code.len(), |length| start + length)
}

/// Returns a package reference for each distinct `lib.pkg.comp` instantiation.
///
/// The file can only be analyzed after `lib.pkg`, as if it contained `use lib.pkg.comp`.
fn component_package_references(
    instantiations: &[VhdlComponentInstantiation],
) -> Vec<VhdlReference> {
    let mut seen = FxHashSet::default();
    let mut references = Vec::new();
    for instantiation in instantiations {
        let (Some(library), Some(package)) = (&instantiation.library, &instantiation.package)
        else {
            continue;
        };
        let reference = VhdlReference::new(
            ReferenceType::Package,
            library,
            package,
            Some(&instantiation.component),
        );
        if seen.insert(reference.clone()) {
            references.push(reference);
        }
    }
    references
}

/// Returns the libraries that the library clauses of `code` name.
///
/// They are in source order and have no duplicates.
fn find_library_clauses(code: &[u8]) -> Vec<String> {
    let mut libraries: Vec<String> = Vec::new();
    for captures in LIBRARY_CLAUSE_RE.captures_iter(code) {
        for name in group_bytes(&captures, "ids")
            .split(|&byte| byte == b',')
            .map(python_strip)
        {
            let name = latin1(name);
            if !libraries.contains(&name) {
                libraries.push(name);
            }
        }
    }
    libraries
}

fn find_references(code: &[u8], source: &[u8]) -> Vec<VhdlReference> {
    let mut references = Vec::new();

    for captures in USES_RE.captures_iter(code) {
        let reference_type = if group_bytes(&captures, "use_type") == b"use" {
            ReferenceType::Package
        } else {
            ReferenceType::Context
        };
        let mut ids = vec![python_strip(group_bytes(&captures, "id"))];
        let extra = group_bytes(&captures, "extra");
        if !extra.is_empty() {
            ids.extend(extra.split(|&byte| byte == b',').skip(1).map(python_strip));
        }
        for id in ids {
            let spans: Vec<&[u8]> = id.split(|&byte| byte == b'.').collect();
            let parts: Vec<String> = spans.iter().map(|part| latin1(part)).collect();
            let (library, design_unit) = (&parts[0], parts.get(1).map_or("", String::as_str));
            let unit_spelling = spans
                .get(1)
                .map_or_else(String::new, |part| spelling_of(source, code, part));
            if parts.len() > 2 {
                for name_within in &parts[2..] {
                    references.push(
                        VhdlReference::new(reference_type, library, design_unit, Some(name_within))
                            .with_spelling(unit_spelling.clone()),
                    );
                }
            } else {
                references.push(
                    VhdlReference::new(reference_type, library, design_unit, None)
                        .with_spelling(unit_spelling),
                );
            }
        }
    }

    references.extend(
        ENTITY_REFERENCE_RE
            .captures_iter(code)
            .map(|captures| VhdlReference {
                reference_type: ReferenceType::Entity,
                library: group(&captures, "lib"),
                design_unit: group(&captures, "ent"),
                name_within: optional_group(&captures, "arch"),
                spelling: spelling(source, &captures, "ent"),
            }),
    );

    references.extend(
        CONFIGURATION_REFERENCE_RE
            .captures_iter(code)
            .map(|captures| VhdlReference {
                reference_type: ReferenceType::Configuration,
                library: group(&captures, "lib"),
                design_unit: group(&captures, "cfg"),
                name_within: None,
                spelling: spelling(source, &captures, "cfg"),
            }),
    );

    references.extend(
        PACKAGE_INSTANCE_REFERENCE_RE
            .captures_iter(code)
            .map(|captures| VhdlReference {
                reference_type: ReferenceType::Package,
                library: group(&captures, "lib"),
                design_unit: group(&captures, "name"),
                name_within: None,
                spelling: spelling(source, &captures, "name"),
            }),
    );

    references
}

/// Finds the component declarations, and the selected names that are references.
///
/// One pass over `code` finds both, because each pass takes time in large netlists.
///
/// The `component` keyword starts a declaration unless it follows a colon, as in an instantiation,
/// or an `end`.
///
/// A selected name `lib.unit.x` is a [`ReferenceType::SelectedName`] reference if `lib` is `work`
/// or one of `libraries`, the libraries of the file's library clauses.
/// There is only one such reference per unit, and none if `references` already contains a package
/// reference to the unit.
/// A name that continues another one, such as `lib.unit.x` in `a.lib.unit.x`, is skipped.
fn find_declarations_and_selected_names(
    code: &[u8],
    source: &[u8],
    libraries: &[String],
    references: &[VhdlReference],
) -> (Vec<VhdlComponentDeclaration>, Vec<VhdlReference>) {
    let mut alternatives = vec!["component".to_owned()];
    alternatives.extend(
        libraries
            .iter()
            .map(String::as_str)
            .chain((!libraries.iter().any(|library| library == "work")).then_some("work"))
            .map(|library| format!(r"{}\.", escape_bytes(library.as_bytes()))),
    );
    let mut seen: FxHashSet<(String, String)> = references
        .iter()
        .filter(|reference| reference.is_package_reference())
        .map(|reference| (reference.library.clone(), reference.design_unit.clone()))
        .collect();
    let mut declarations = Vec::new();
    let mut selected_names = Vec::new();
    // A search for literals alone is the fastest, so the names after them are parsed here.
    for matched in lowercase_regex(&alternatives.join("|")).find_iter(code) {
        let start = matched.start();
        if start > 0 && (is_python_word(code[start - 1]) || matches!(code[start - 1], b'.' | b'\\'))
        {
            continue;
        }
        if matched.as_bytes() == b"component" {
            let before = python_strip(&code[..start]);
            let after_end = before
                .strip_suffix(b"end")
                .is_some_and(|rest| rest.last().is_none_or(|&byte| !is_python_word(byte)));
            let name_start = skip_python_space(code, matched.end());
            if before.last() == Some(&b':') || after_end || name_start == matched.end() {
                continue;
            }
            if let Some(name_end) = identifier_end(code, name_start) {
                declarations.push(VhdlComponentDeclaration {
                    identifier: latin1(&code[name_start..name_end]),
                    declared_name: latin1(&source[name_start..name_end]),
                });
            }
            continue;
        }
        let [library, unit, within, ..] = dotted_name(code, start)[..] else {
            continue;
        };
        let library = latin1(&code[library.0..library.1]);
        let design_unit = latin1(&code[unit.0..unit.1]);
        if !seen.insert((library.clone(), design_unit.clone())) {
            continue;
        }
        selected_names.push(
            VhdlReference::new(
                ReferenceType::SelectedName,
                &library,
                &design_unit,
                Some(&latin1(&code[within.0..within.1])),
            )
            .with_spelling(latin1(&source[unit.0..unit.1])),
        );
    }
    (declarations, selected_names)
}

/// Returns the verification units, and adds the references to other verification units to
/// `references`.
///
/// These references come from inherit specifications and from the `use vunit` of configurations.
/// Inherit specifications are only found at the start of a unit's items, where PSL 7.2 puts them.
///
/// The parentheses before the brace of a unit contain either the hierarchical name of its binding
/// or a list of formal parameters.
/// A unit with formal parameters has no binding.
/// `libraries` are the libraries of the file's library clauses, which decide how a binding `lib.e`
/// is read; see [`VhdlVunitBinding::library`].
fn find_verification_units(
    code: &[u8],
    source: &[u8],
    lines: &LineIndex<'_>,
    libraries: &[String],
    references: &mut Vec<VhdlReference>,
) -> Vec<VhdlVerificationUnit> {
    let mut units = Vec::new();
    for captures in VERIFICATION_UNIT_RE.captures_iter(code) {
        let Some(open) = captures.name("open") else {
            continue;
        };
        let (binding, items) = if open.as_bytes() == b"(" {
            let Ok(length) = find_closing_parenthesis(&code[open.end()..]) else {
                continue;
            };
            let brace = skip_python_space(code, open.end() + length);
            if code.get(brace) != Some(&b'{') {
                continue;
            }
            (
                vunit_binding(code, source, open.end(), libraries),
                brace + 1,
            )
        } else {
            (None, open.end())
        };
        let kind = match group_bytes(&captures, "kind") {
            b"vunit" => VhdlVunitKind::Vunit,
            b"vprop" => VhdlVunitKind::Vprop,
            _ => VhdlVunitKind::Vmode,
        };
        units.push(VhdlVerificationUnit {
            kind,
            identifier: group(&captures, "id"),
            declared_name: spelling(source, &captures, "id"),
            range: lines.range(captures.name("id").map_or(0..0, |found| found.range())),
            binding,
        });
        inherited_units(code, source, items, references);
    }
    for captures in USE_VUNIT_RE.captures_iter(code) {
        if let Some(names) = captures.name("names") {
            unit_names(code, source, names.start(), references);
        }
    }
    units
}

/// Returns the binding of a verification unit, or `None` if it has a formal parameter list instead.
///
/// `start` is the offset after the opening parenthesis.
fn vunit_binding(
    code: &[u8],
    source: &[u8],
    start: usize,
    libraries: &[String],
) -> Option<VhdlVunitBinding> {
    let names = dotted_name(code, skip_python_space(code, start));
    let &(_, names_end) = names.last()?;
    let text = |(from, to): (usize, usize)| latin1(&code[from..to]);
    let after_names = skip_python_space(code, names_end);
    let ((library, entity), architecture, rest) = if code.get(after_names) == Some(&b'(') {
        let architecture_start = skip_python_space(code, after_names + 1);
        let architecture_end = identifier_end(code, architecture_start)?;
        let close = skip_python_space(code, architecture_end);
        if code.get(close) != Some(&b')') {
            return None;
        }
        let names = match names[..] {
            [entity] => (None, entity),
            [library, entity, ..] => (Some(library), entity),
            [] => return None,
        };
        (
            names,
            Some(text((architecture_start, architecture_end))),
            close + 1,
        )
    } else {
        let names = match names[..] {
            [library, entity, ..]
                if text(library) == "work" || libraries.contains(&text(library)) =>
            {
                (Some(library), entity)
            },
            [entity, ..] => (None, entity),
            [] => return None,
        };
        (names, None, after_names)
    };
    // In a formal parameter list, another name follows here.
    if !matches!(
        code.get(skip_python_space(code, rest)),
        Some(&(b')' | b'.' | b'/'))
    ) {
        return None;
    }
    Some(VhdlVunitBinding {
        library: library.map(text),
        entity: text(entity),
        spelling: latin1(&source[entity.0..entity.1]),
        architecture,
    })
}

/// Adds a reference for each unit that the inherit specifications of a verification unit name.
///
/// `start` is the offset at which the items of the unit start.
fn inherited_units(code: &[u8], source: &[u8], start: usize, references: &mut Vec<VhdlReference>) {
    let mut position = start;
    loop {
        let mut word = skip_python_space(code, position);
        let Some(mut word_end) = identifier_end(code, word) else {
            return;
        };
        if &code[word..word_end] == b"nontransitive" {
            word = skip_python_space(code, word_end);
            let Some(end) = identifier_end(code, word) else {
                return;
            };
            word_end = end;
        }
        if &code[word..word_end] != b"inherit" {
            return;
        }
        match unit_names(code, source, word_end, references) {
            Some(end) if code.get(end) == Some(&b';') => position = end + 1,
            _ => return,
        }
    }
}

/// Adds a reference for each name of a comma-separated list of verification units.
///
/// A name has the form `v` or `lib.v`, and the list starts at `start`.
/// Returns the offset after the list, or `None` if a name is missing or has another form.
fn unit_names(
    code: &[u8],
    source: &[u8],
    start: usize,
    references: &mut Vec<VhdlReference>,
) -> Option<usize> {
    let mut position = start;
    loop {
        let names = dotted_name(code, skip_python_space(code, position));
        let (library, unit) = match names[..] {
            [unit] => ("work".to_owned(), unit),
            [library, unit] => (latin1(&code[library.0..library.1]), unit),
            _ => return None,
        };
        references.push(
            VhdlReference::new(
                ReferenceType::VerificationUnit,
                &library,
                &latin1(&code[unit.0..unit.1]),
                None,
            )
            .with_spelling(latin1(&source[unit.0..unit.1])),
        );
        let after = skip_python_space(code, unit.1);
        if code.get(after) != Some(&b',') {
            return Some(after);
        }
        position = after + 1;
    }
}
