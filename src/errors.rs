use crate::output::Diagnostic;
use crate::providers::{ProviderError, ProviderErrorKind};

/// Every failure a command can report. The variant decides the exit code.
#[derive(Debug, thiserror::Error)]
pub enum MusterError {
    #[error("{0}")]
    Operational(String),
    #[error("{0}")]
    Usage(String),
    #[error("{message}")]
    InvalidConfig {
        message: String,
        path: Option<String>,
    },
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Security(String),
    /// The Cloud accepted another publication first (`409 revision_conflict`):
    /// this machine's bundle is retained there as a conflict proposal and its
    /// local history is untouched.
    #[error("{0}")]
    Conflict(String),
    /// Cloud answered `429 rate_limited` and the request was not applied
    /// (after the one allowed retry, or because it is not safe to repeat).
    #[error("{0}")]
    RateLimited(String),
    #[error("interrupted")]
    Interrupted,
    /// A typed secret-provider failure; its kind decides code and exit code.
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error("{source}")]
    Reported {
        source: Box<Self>,
        code: &'static str,
        suggestion: Option<String>,
    },
}

impl MusterError {
    pub(crate) fn with_diagnostic(self, code: &'static str, suggestion: Option<String>) -> Self {
        Self::Reported {
            source: Box::new(self),
            code,
            suggestion,
        }
    }

    pub(crate) fn map_source(self, map: impl FnOnce(Self) -> Self) -> Self {
        match self {
            Self::Reported {
                source,
                code,
                suggestion,
            } => source.map_source(map).with_diagnostic(code, suggestion),
            other => map(other),
        }
    }

    pub(crate) fn unreported(&self) -> &Self {
        match self {
            Self::Reported { source, .. } => source.unreported(),
            other => other,
        }
    }

    /// Exit code from the spec table.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Operational(_) => 1,
            Self::Usage(_) => 2,
            Self::InvalidConfig { .. } => 3,
            Self::Unavailable(_) => 4,
            Self::Security(_) => 5,
            Self::Conflict(_) => 1,
            Self::RateLimited(_) => 1,
            Self::Interrupted => 130,
            Self::Provider(e) => e.exit_code(),
            Self::Reported { source, .. } => source.exit_code(),
        }
    }

    /// Stable machine-readable diagnostic code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Operational(_) => "operational",
            Self::Usage(_) => "usage",
            Self::InvalidConfig { .. } => "invalid_config",
            Self::Unavailable(_) => "unavailable",
            Self::Security(_) => "security",
            Self::Conflict(_) => "revision_conflict",
            Self::RateLimited(_) => "cloud_rate_limited",
            Self::Interrupted => "interrupted",
            Self::Provider(e) => e.code(),
            Self::Reported { code, .. } => code,
        }
    }

    pub fn to_diagnostic(&self) -> Diagnostic {
        if let Self::Reported {
            source,
            code,
            suggestion,
        } = self
        {
            let mut diagnostic = source.to_diagnostic();
            diagnostic.code = (*code).into();
            diagnostic.suggestion = suggestion.clone();
            return diagnostic;
        }
        let diag = Diagnostic::error(self.code(), self.to_string());
        match self {
            Self::InvalidConfig {
                path: Some(path), ..
            } => diag.with_path(path.clone()),
            Self::Provider(error) if error.kind == ProviderErrorKind::NotFound => {
                diag.with_suggestion("muster secret list")
            }
            _ => diag,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::MusterError::*;

    #[test]
    fn exit_codes_match_the_spec_table() {
        let cases = [
            (Operational("x".into()), 1),
            (Usage("x".into()), 2),
            (
                InvalidConfig {
                    message: "x".into(),
                    path: None,
                },
                3,
            ),
            (Unavailable("x".into()), 4),
            (Security("x".into()), 5),
            (Conflict("x".into()), 1),
            (RateLimited("x".into()), 1),
            (Interrupted, 130),
        ];
        for (err, code) in cases {
            assert_eq!(err.exit_code(), code, "{err:?}");
        }
    }
}
