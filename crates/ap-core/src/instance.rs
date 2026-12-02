use std::fmt;
use std::str::FromStr;

/// Why a string is not a valid [`InstanceSpecifier`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceSpecifierError {
    /// The string is empty.
    Empty,
    /// A path segment is empty (leading, trailing or doubled `/`).
    EmptySegment,
    /// A segment contains a character other than ASCII letters, digits or `_`, or starts with a
    /// digit.
    InvalidSegment(String),
}

impl fmt::Display for InstanceSpecifierError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("instance specifier is empty"),
            Self::EmptySegment => f.write_str("instance specifier has an empty path segment"),
            Self::InvalidSegment(s) => write!(f, "invalid path segment `{s}`"),
        }
    }
}

impl std::error::Error for InstanceSpecifierError {}

/// A validated model path identifying a port or process, for example `Vehicle/Speed/Sensor`.
///
/// Construction is the only validation point, so holding an `InstanceSpecifier` proves the string
/// is well formed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InstanceSpecifier(String);

impl InstanceSpecifier {
    /// Parses and validates `s`.
    pub fn new(s: impl Into<String>) -> Result<Self, InstanceSpecifierError> {
        let s = s.into();
        if s.is_empty() {
            return Err(InstanceSpecifierError::Empty);
        }
        for segment in s.split('/') {
            if segment.is_empty() {
                return Err(InstanceSpecifierError::EmptySegment);
            }
            let mut chars = segment.chars();
            let first_ok = chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
            if !first_ok || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(InstanceSpecifierError::InvalidSegment(segment.to_owned()));
            }
        }
        Ok(Self(s))
    }

    /// The path as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Iterates over the path segments.
    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }
}

impl FromStr for InstanceSpecifier {
    type Err = InstanceSpecifierError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl fmt::Display for InstanceSpecifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for InstanceSpecifier {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_paths() {
        let i: InstanceSpecifier = "Vehicle/Speed_1/Sensor".parse().unwrap();
        assert_eq!(
            i.segments().collect::<Vec<_>>(),
            ["Vehicle", "Speed_1", "Sensor"]
        );
        assert_eq!(i.to_string(), "Vehicle/Speed_1/Sensor");
    }

    #[test]
    fn rejects_malformed() {
        assert_eq!(
            InstanceSpecifier::new(""),
            Err(InstanceSpecifierError::Empty)
        );
        assert_eq!(
            InstanceSpecifier::new("/a"),
            Err(InstanceSpecifierError::EmptySegment)
        );
        assert_eq!(
            InstanceSpecifier::new("a//b"),
            Err(InstanceSpecifierError::EmptySegment)
        );
        assert_eq!(
            InstanceSpecifier::new("a/"),
            Err(InstanceSpecifierError::EmptySegment)
        );
        assert!(matches!(
            InstanceSpecifier::new("1abc"),
            Err(InstanceSpecifierError::InvalidSegment(_))
        ));
        assert!(matches!(
            InstanceSpecifier::new("a/b c"),
            Err(InstanceSpecifierError::InvalidSegment(_))
        ));
    }
}
