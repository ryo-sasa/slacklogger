use std::fmt;

/// Errors crossing the core/adapters boundary.
///
/// Variants intentionally carry only static labels.  Callers can use
/// [`ArchiveError::code`] for a stable wire/API code without exposing SQL,
/// upstream response bodies, bearer tokens, or message text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArchiveError {
    InvalidInput(&'static str),
    Unauthenticated,
    NotFound,
    Forbidden,
    CursorStale,
    Unavailable,
    SemanticUnavailable,
    Conflict,
    Internal,
}

impl ArchiveError {
    pub const fn code(self) -> &'static str {
        match self {
            // The payload is restricted to a `'static str` chosen by core
            // validation, so it is safe to use as the stable wire code.
            Self::InvalidInput(code) => code,
            Self::Unauthenticated => "authentication_required",
            Self::NotFound => "resource_not_found",
            Self::Forbidden => "operation_forbidden",
            Self::CursorStale => "cursor_stale",
            Self::Unavailable => "archive_unavailable",
            Self::SemanticUnavailable => "semantic_unavailable",
            Self::Conflict => "conflict",
            Self::Internal => "internal_error",
        }
    }

    /// A safe, static message suitable for logs or a JSON error envelope.
    pub const fn message(self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "The supplied input is invalid.",
            Self::Unauthenticated => "Authentication is required.",
            Self::NotFound => "The requested resource was not found.",
            Self::Forbidden => "The operation is not permitted.",
            Self::CursorStale => "The cursor is no longer valid.",
            Self::Unavailable => "The archive is temporarily unavailable.",
            Self::SemanticUnavailable => "Semantic search is temporarily unavailable.",
            Self::Conflict => "The operation conflicts with the current state.",
            Self::Internal => "An internal archive error occurred.",
        }
    }
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for ArchiveError {}

#[cfg(test)]
mod tests {
    use super::ArchiveError;

    #[test]
    fn codes_are_stable_without_exposing_input_details() {
        let error = ArchiveError::InvalidInput("unsupported_mode");
        assert_eq!(error.code(), "unsupported_mode");
        assert_eq!(error.to_string(), "The supplied input is invalid.");
        assert!(!error.to_string().contains("unsupported_mode"));
    }
}
