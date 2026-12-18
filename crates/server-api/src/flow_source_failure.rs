//! Closed reasons carried by the existing Flow route error envelope.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlowSourceFailureReason {
    InvalidSource,
    SelectorNotFound,
    SelectedContentMissing,
    BuiltinEvaluationFailed,
    StorageFailed,
}

impl FlowSourceFailureReason {
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidSource => "flow_source_invalid",
            Self::SelectorNotFound => "flow_selector_not_found",
            Self::SelectedContentMissing => "flow_selected_content_missing",
            Self::BuiltinEvaluationFailed => "flow_builtin_evaluation_failed",
            Self::StorageFailed => "flow_source_storage_failed",
        }
    }

    pub const fn status(self) -> u16 {
        match self {
            Self::InvalidSource => 400,
            Self::SelectorNotFound => 404,
            Self::SelectedContentMissing | Self::BuiltinEvaluationFailed | Self::StorageFailed => {
                500
            }
        }
    }

    pub const fn explanation(self) -> &'static str {
        match self {
            Self::InvalidSource => "The supplied Flow source did not compile.",
            Self::SelectorNotFound => "No Flow was found for the requested selector.",
            Self::SelectedContentMissing => "The selected Flow version has no saved content.",
            Self::BuiltinEvaluationFailed => "The built-in Flow could not be evaluated.",
            Self::StorageFailed => "Flow source storage returned an error.",
        }
    }

    /// Require both the closed resolution code and the actual HTTP status. An
    /// authorization error or malformed response is not evidence of absence.
    pub fn from_resolve_response(status: u16, error: &crate::RepositoryApiError) -> Option<Self> {
        [
            Self::SelectorNotFound,
            Self::SelectedContentMissing,
            Self::BuiltinEvaluationFailed,
            Self::StorageFailed,
        ]
        .into_iter()
        .find(|reason| reason.status() == status && reason.code() == error.error)
    }
}

impl std::fmt::Display for FlowSourceFailureReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.explanation())
    }
}
