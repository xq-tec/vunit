// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Library names, and the archive file names that `risim analyze` gives them.
//!
//! A library name is a VHDL basic or extended identifier (IEEE 1076-2008 15.4) in the form that
//! `risim analyze --work` reads, such as `lib` or `\My Lib\`.
//!
//! This is a copy of the reader and the encoding of risim-analyze (`library_name` and
//! `archive_stem` in `risim_analyze::libraries`), since this crate builds without riSim's
//! crates; a test in risim-lsp, which depends on both, keeps them equal.
//!
//! - A basic identifier is a Latin-1 letter, then Latin-1 letters and digits, which single
//!   underlines may separate; it compares case-insensitively.
//! - An extended identifier is written between backslashes, with inner backslashes doubled, and
//!   has graphic Latin-1 characters only; it compares exactly.
//! - The [key](LibraryName::key) of a name is equal for equal names: a basic identifier in
//!   lowercase, an extended one as written.
//! - The [file stem](LibraryName::file_stem) of the archive is the key with every character other
//!   than an ASCII lowercase letter, a digit, or `_` written as `%XX`, its Latin-1 code in
//!   uppercase hexadecimal: `ÄLib` is `%E4lib`, and `\My Lib\` is `%5C%4Dy%20%4Cib%5C`.
//! - The [scan key](LibraryName::scan_key) is the name as the dependency scan of
//!   [`vhdl_parser`](crate::vhdl_parser) sees it in a library clause, which lowercases the whole
//!   VHDL text, so it can't tell `\Lib\` from `\lib\`.

use std::fmt::Write as _;

use thiserror::Error;

/// The longest file name of an archive, in bytes, which common file systems allow.
const MAX_FILE_NAME: usize = 255;

/// The extension of an archive file.
const ARCHIVE_EXTENSION: &str = "hlib";

/// A valid library name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryName {
    /// The name as written.
    written: String,
    /// The key: a basic identifier in lowercase, an extended one as written.
    key: String,
    /// The Latin-1 lowercase form of the name as written.
    scan_key: String,
}

/// A text is no library name.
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

/// Parses `text` as a library name, a basic or an extended identifier.
///
/// # Errors
///
/// Fails if `text` is no identifier, or if the file name of its archive would be longer than 255
/// bytes, as `risim analyze` does.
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
    /// The name as written.
    pub fn written(&self) -> &str {
        &self.written
    }

    /// The key, which is equal for equal names: a basic identifier in lowercase, an extended one
    /// as written.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The stem of the archive file, `<stem>.hlib`, and the name of the library's directory.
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

    /// The name as the dependency scan sees it in a library clause: the name as written, with its
    /// Latin-1 letters in lowercase, backslashes included.
    pub fn scan_key(&self) -> &str {
        &self.scan_key
    }
}

/// Returns `true` if `text` is a basic identifier: a Latin-1 letter, then letters and digits,
/// each underline between two of them.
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

/// Returns `text` with its Latin-1 uppercase letters in lowercase: `A` to `Z`, and `À` to `Þ`
/// without `×`; `ß` and `ÿ` have no uppercase form.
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
        // equal names have equal keys, and names that differ only in case equal scan keys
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

    /// Checks that texts that are no identifiers, and names whose archive file name would be too
    /// long, are rejected.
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
