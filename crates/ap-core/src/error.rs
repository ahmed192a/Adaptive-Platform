use std::fmt;

/// Identifier of an error domain (one per crate that reports errors).
///
/// Values are implementation choices, not the SWS table values, and are documented in
/// `doc/spec-conformance`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DomainId(pub u64);

/// A numeric error as it crosses a process boundary: the domain and the value within it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ErrorCode {
    domain: DomainId,
    value: i32,
}

impl ErrorCode {
    /// Creates an error code from its parts.
    #[must_use]
    pub const fn new(domain: DomainId, value: i32) -> Self {
        Self { domain, value }
    }

    /// The domain the value belongs to.
    #[must_use]
    pub const fn domain(self) -> DomainId {
        self.domain
    }

    /// The numeric value within the domain.
    #[must_use]
    pub const fn value(self) -> i32 {
        self.value
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#018x}:{}", self.domain.0, self.value)
    }
}

/// Implemented by the error enum of every cluster so it can be flattened to an [`ErrorCode`].
pub trait AutosarError: std::error::Error {
    /// Domain of this error type.
    const DOMAIN: DomainId;

    /// Numeric value of this particular error.
    fn value(&self) -> i32;

    /// The (domain, value) pair for transport.
    fn code(&self) -> ErrorCode {
        ErrorCode::new(Self::DOMAIN, self.value())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Boom;
    impl fmt::Display for Boom {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("boom")
        }
    }
    impl std::error::Error for Boom {}
    impl AutosarError for Boom {
        const DOMAIN: DomainId = DomainId(0x8000_0000_0000_0999);
        fn value(&self) -> i32 {
            7
        }
    }

    #[test]
    fn code_carries_domain_and_value() {
        let code = Boom.code();
        assert_eq!(code.domain(), Boom::DOMAIN);
        assert_eq!(code.value(), 7);
    }

    #[test]
    fn display_is_stable() {
        assert_eq!(Boom.code().to_string(), "0x8000000000000999:7");
    }
}
