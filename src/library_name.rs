// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Library names, and the names of the archive files that belong to them.
//!
//! A library name is written as in `risim analyze --work`: as a VHDL basic or extended identifier
//! (LRM 15.4), such as `lib` or `\My Lib\`.
//!
//! - A *basic identifier* consists of Latin-1 letters, digits, and single underlines between them,
//!   and starts with a letter. Its case doesn't matter.
//! - An *extended identifier* is enclosed in backslashes, and may contain any graphic Latin-1
//!   character. A backslash in it is doubled. Its case matters.
//!
//! A name has three derived forms:
//!
//! - The [key](LibraryName::key) identifies the library: equal names have equal keys. It is a basic
//!   identifier in lowercase, or an extended identifier as written.
//! - The [file stem](LibraryName::file_stem) is the name of the archive file without its extension.
//!   It is the key, in which every character other than an ASCII lowercase letter, a digit, or `_`
//!   is written as `%XX`, its Latin-1 code in uppercase hexadecimal. For example, `ÄLib` becomes
//!   `%E4lib`, and `\My Lib\` becomes `%5C%4Dy%20%4Cib%5C`.
//! - The [scan key](LibraryName::scan_key) is the name as [`vhdl_parser`](crate::vhdl_parser) finds
//!   it in a library clause. The parser converts the whole VHDL text to lowercase, so it can't
//!   distinguish `\Lib\` from `\lib\`.
//!
//! The rules are those of `library_name` and `archive_stem` in `risim_analyze::libraries`.
//! They are implemented again here because this crate doesn't depend on riSim's crates.
//! A test in `risim-lsp`, which depends on both, checks that they agree.

use std::fmt::Write as _;

use thiserror::Error;

/// The maximum length of a file name in bytes on common file systems.
const MAX_FILE_NAME: usize = 255;

/// The extension of an archive file.
const ARCHIVE_EXTENSION: &str = "hlib";

/// A valid library name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryName {
    /// The name as written.
    written: String,
    /// The [key](LibraryName::key).
    key: String,
    /// The [scan key](LibraryName::scan_key).
    scan_key: String,
}

/// The reason why a text isn't a valid library name.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LibraryNameError {
    /// The text is neither a basic nor an extended identifier.
    #[error("the library name `{0}` is neither a basic nor an extended identifier (LRM 15.4)")]
    NotAnIdentifier(String),
    /// The file name of the archive would be too long.
    #[error(
        "the library name `{name}` is too long: the file name of its archive would have {bytes} \
         bytes, more than {MAX_FILE_NAME}"
    )]
    TooLong {
        /// The name.
        name: String,
        /// The length of the archive's file name.
        bytes: usize,
    },
}

/// Parses `text` as a library name.
///
/// # Errors
///
/// Fails if `text` is neither a basic nor an extended identifier, or if the file name of its
/// archive would be longer than 255 bytes.
/// `risim analyze` rejects the same names.
pub fn parse(text: &str) -> Result<LibraryName, LibraryNameError> {
    let key = if let Some(inner) = text
        .strip_prefix('\\')
        .and_then(|rest| rest.strip_suffix('\\'))
    {
        let mut characters = inner.chars();
        let mut empty = true;
        while let Some(character) = characters.next() {
            empty = false;
            let graphic = matches!(character, ' '..='~' | '\u{a0}'..='\u{ff}');
            if !graphic || (character == '\\' && characters.next() != Some('\\')) {
                return Err(LibraryNameError::NotAnIdentifier(text.to_owned()));
            }
        }
        if empty {
            return Err(LibraryNameError::NotAnIdentifier(text.to_owned()));
        }
        text.to_owned()
    } else if is_basic_identifier(text) {
        lowercase_latin1(text)
    } else {
        return Err(LibraryNameError::NotAnIdentifier(text.to_owned()));
    };
    let name = LibraryName {
        written: text.to_owned(),
        key,
        scan_key: lowercase_latin1(text),
    };
    let bytes = name.file_stem().len() + 1 + ARCHIVE_EXTENSION.len();
    if bytes > MAX_FILE_NAME {
        return Err(LibraryNameError::TooLong {
            name: text.to_owned(),
            bytes,
        });
    }
    Ok(name)
}

impl LibraryName {
    /// Returns the name as written.
    pub fn written(&self) -> &str {
        &self.written
    }

    /// Returns the key, which identifies the library.
    ///
    /// It is a basic identifier in lowercase, or an extended identifier as written.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Returns the name of the archive file without `.hlib`, which is also the name of the
    /// library's directory.
    pub fn file_stem(&self) -> String {
        let mut stem = String::with_capacity(self.key.len());
        for character in self.key.chars() {
            if character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_' {
                stem.push(character);
            } else {
                let _infallible = write!(stem, "%{:02X}", u32::from(character));
            }
        }
        stem
    }

    /// Returns the name as the dependency scan finds it in a library clause.
    ///
    /// It is the name as written, including backslashes, with its Latin-1 letters in lowercase.
    pub fn scan_key(&self) -> &str {
        &self.scan_key
    }
}

/// Returns whether `text` is a basic identifier.
///
/// It must start with a Latin-1 letter, and continue with letters, digits, and single underlines
/// between them.
fn is_basic_identifier(text: &str) -> bool {
    let letter = |character: char| {
        character.is_ascii_alphabetic()
            || (matches!(character, '\u{c0}'..='\u{ff}')
                && !matches!(character, '\u{d7}' | '\u{f7}'))
    };
    let mut characters = text.chars();
    if !characters.next().is_some_and(letter) {
        return false;
    }
    let mut underline = false;
    for character in characters {
        if character == '_' {
            if underline {
                return false;
            }
            underline = true;
        } else if letter(character) || character.is_ascii_digit() {
            underline = false;
        } else {
            return false;
        }
    }
    !underline
}

/// Returns `text` with its Latin-1 uppercase letters in lowercase.
///
/// These are `A` to `Z`, and `À` to `Þ` without `×`.
/// The letters `ß` and `ÿ` have no uppercase form in Latin-1.
pub(crate) fn lowercase_latin1(text: &str) -> String {
    text.chars()
        .map(|character| match character {
            'A'..='Z' | '\u{c0}'..='\u{d6}' | '\u{d8}'..='\u{de}' => {
                char::from_u32(u32::from(character) + 0x20).unwrap_or(character)
            },
            _ => character,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks the keys, scan keys, and file stems of valid names.
    #[test]
    fn valid_names() {
        for (text, key, scan_key, stem) in [
            ("work", "work", "work", "work"),
            ("My_Lib", "my_lib", "my_lib", "my_lib"),
            ("\u{c4}Lib", "\u{e4}lib", "\u{e4}lib", "%E4lib"),
            ("stra\u{df}e", "stra\u{df}e", "stra\u{df}e", "stra%DFe"),
            (r"\My Lib\", r"\My Lib\", r"\my lib\", "%5C%4Dy%20%4Cib%5C"),
            (r"\a\\b\", r"\a\\b\", r"\a\\b\", "%5Ca%5C%5Cb%5C"),
            (r"\a.b\", r"\a.b\", r"\a.b\", "%5Ca%2Eb%5C"),
            (r"\%\", r"\%\", r"\%\", "%5C%25%5C"),
        ] {
            let name = parse(text).unwrap();
            assert_eq!(name.written(), text);
            assert_eq!(name.key(), key, "{text}");
            assert_eq!(name.scan_key(), scan_key, "{text}");
            assert_eq!(name.file_stem(), stem, "{text}");
        }
        // Equal names have equal keys, and names that differ only in case have equal scan keys.
        assert_eq!(parse("LIB").unwrap().key(), parse("lib").unwrap().key());
        assert_ne!(
            parse(r"\Lib\").unwrap().key(),
            parse(r"\lib\").unwrap().key()
        );
        assert_eq!(
            parse(r"\Lib\").unwrap().scan_key(),
            parse(r"\lib\").unwrap().scan_key()
        );
        assert_ne!(parse(r"\lib\").unwrap().key(), parse("lib").unwrap().key());
    }

    /// Checks that a text is rejected if it isn't an identifier, or if the file name of its archive
    /// would be too long.
    #[test]
    fn invalid_names() {
        for text in [
            "", "2lib", "_lib", "lib_", "a__b", "a-b", "a.b", "a b", "\u{3b1}", "a\u{b5}", r"\lib",
            r"\a\b\", r"\\", "\\a\tb\\",
        ] {
            assert_eq!(
                parse(text),
                Err(LibraryNameError::NotAnIdentifier(text.to_owned())),
                "{text:?}"
            );
        }
        parse(&"a".repeat(250)).unwrap();
        assert!(matches!(
            parse(&"a".repeat(251)),
            Err(LibraryNameError::TooLong { bytes: 256, .. })
        ));
        parse(&format!("\\{}\\", "A".repeat(81))).unwrap();
        parse(&format!("\\{}\\", "A".repeat(82))).unwrap_err();
    }
}
