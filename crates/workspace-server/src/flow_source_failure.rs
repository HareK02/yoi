use server_api::{
    Diagnostic, DiagnosticSeverity, RepositoryApiError,
    flow_source_failure::FlowSourceFailureReason as Reason,
};

#[derive(Debug, thiserror::Error)]
pub enum FlowSourceFailure {
    #[error("the supplied Flow source did not compile")]
    InvalidSource(#[source] flow::FlowCompileError),
    #[error("no Flow matched the selector")]
    SelectorNotFound,
    #[error("selected Flow content is missing")]
    SelectedContentMissing,
    #[error("the built-in Flow could not be evaluated")]
    BuiltinEvaluationFailed(#[source] flow::FlowCompileError),
    #[error("Flow source storage returned an error")]
    StorageFailed(#[source] Box<crate::Error>),
}

impl FlowSourceFailure {
    pub(crate) fn from_storage(error: crate::Error) -> crate::Error {
        match error {
            // A store caller may compile the same submitted source as an invariant check.
            crate::Error::FlowSource(_) => error,
            _ => Self::StorageFailed(Box::new(error)).into(),
        }
    }

    pub(crate) fn reason(&self) -> Reason {
        match self {
            Self::InvalidSource(_) => Reason::InvalidSource,
            Self::SelectorNotFound => Reason::SelectorNotFound,
            Self::SelectedContentMissing => Reason::SelectedContentMissing,
            Self::BuiltinEvaluationFailed(_) => Reason::BuiltinEvaluationFailed,
            Self::StorageFailed(_) => Reason::StorageFailed,
        }
    }

    /// Called only after existing route admission. Only diagnostics about the
    /// caller's own submitted bytes are public; built-in and SQL causes are not.
    pub(crate) fn public_error(&self) -> RepositoryApiError {
        let reason = self.reason();
        let diagnostics = match self {
            Self::InvalidSource(error) => error
                .diagnostics
                .iter()
                .take(16)
                .map(|d| Diagnostic {
                    code: d.code.clone(),
                    severity: DiagnosticSeverity::Error,
                    message: format!(
                        "{}: {}",
                        printable(&d.path, 160),
                        printable(&d.message, 512)
                    ),
                })
                .collect(),
            _ => Vec::new(),
        };
        RepositoryApiError::new(
            reason.status(),
            reason.code(),
            reason.explanation(),
            diagnostics,
        )
    }
}

fn printable(text: &str, max_chars: usize) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(max_chars)
        .collect()
}
