use std::fmt;

/// Minimum length of a Lightning Address alias (in ASCII characters).
pub const MIN_ALIAS_LEN: usize = 4;

/// Maximum length of a Lightning Address alias (in ASCII characters).
pub const MAX_ALIAS_LEN: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AliasError {
    InvalidLength,
    InvalidCharacter,
    Reserved,
}

impl fmt::Display for AliasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength => write!(
                f,
                "alias must be between {MIN_ALIAS_LEN} and {MAX_ALIAS_LEN} characters"
            ),
            Self::InvalidCharacter => {
                write!(
                    f,
                    "alias must contain only ASCII letters a-z and digits 0-9"
                )
            }
            Self::Reserved => write!(f, "alias is reserved"),
        }
    }
}

impl std::error::Error for AliasError {}

/// A validated, lower-case Lightning Address alias (4..=16 ASCII `[a-z0-9]`).
///
/// Can only be constructed through [`Alias::parse`] or [`Alias::parse_with_reserved`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Alias(String);

impl Alias {
    /// Parses `input` as a Lightning Address alias without checking a reserved list.
    ///
    /// ASCII uppercase letters are lower-cased; non-ASCII characters are never folded and
    /// are rejected.
    pub fn parse(input: &str) -> Result<Self, AliasError> {
        let lowered = input.to_ascii_lowercase();
        if !lowered
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        {
            return Err(AliasError::InvalidCharacter);
        }
        if lowered.len() < MIN_ALIAS_LEN || lowered.len() > MAX_ALIAS_LEN {
            return Err(AliasError::InvalidLength);
        }
        Ok(Self(lowered))
    }

    /// Parses `input` as a Lightning Address alias and rejects any entry present in
    /// `reserved` (compared ASCII-case-insensitively).
    pub fn parse_with_reserved<S: AsRef<str>>(
        input: &str,
        reserved: &[S],
    ) -> Result<Self, AliasError> {
        let alias = Self::parse(input)?;
        if reserved
            .iter()
            .any(|entry| entry.as_ref().eq_ignore_ascii_case(&alias.0))
        {
            return Err(AliasError::Reserved);
        }
        Ok(alias)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for Alias {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Alias {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_parsing_rules() {
        let reserved = ["satoshi", "Admin", "support"];

        let cases: &[(&str, Result<&str, AliasError>)] = &[
            // Accepted forms and length boundaries (4 and 16 chars).
            ("abcd", Ok("abcd")),
            ("0123", Ok("0123")),
            ("alice123", Ok("alice123")),
            ("a1b2c3d4e5f6g7h8", Ok("a1b2c3d4e5f6g7h8")),
            // ASCII folding.
            ("Alice", Ok("alice")),
            ("BLIXT01", Ok("blixt01")),
            // Length limits.
            ("", Err(AliasError::InvalidLength)),
            ("abc", Err(AliasError::InvalidLength)),
            ("a1b2c3d4e5f6g7h89", Err(AliasError::InvalidLength)),
            // Disallowed ASCII characters.
            ("alice_1", Err(AliasError::InvalidCharacter)),
            ("alice-1", Err(AliasError::InvalidCharacter)),
            ("alice.1", Err(AliasError::InvalidCharacter)),
            ("alice 1", Err(AliasError::InvalidCharacter)),
            ("alice@x", Err(AliasError::InvalidCharacter)),
            // Non-ASCII characters are refused, never folded.
            ("café", Err(AliasError::InvalidCharacter)),
            ("CAFÉ", Err(AliasError::InvalidCharacter)),
            ("İNFO", Err(AliasError::InvalidCharacter)),
            ("ßeta", Err(AliasError::InvalidCharacter)),
            ("алиса", Err(AliasError::InvalidCharacter)),
            // Reserved aliases (matched after ASCII lower-casing).
            ("satoshi", Err(AliasError::Reserved)),
            ("SATOSHI", Err(AliasError::Reserved)),
            ("admin", Err(AliasError::Reserved)),
            ("Support", Err(AliasError::Reserved)),
        ];

        for &(input, expected) in cases {
            let actual = Alias::parse_with_reserved(input, &reserved);
            match expected {
                Ok(want) => {
                    let alias = actual.unwrap_or_else(|err| {
                        panic!("expected {input:?} to parse as {want:?}, got {err:?}")
                    });
                    assert_eq!(alias.as_str(), want, "input {input:?}");
                }
                Err(want_err) => {
                    assert_eq!(actual, Err(want_err), "input {input:?}");
                }
            }
        }
    }
}
