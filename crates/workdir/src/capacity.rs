use crate::{FilesystemCapacityRequest, WorkdirError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Provider-side conjunctive scope attenuation, applied to the pinned target.
/// Each layer is a union of rules; all layers and provider authority must allow it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckedFilesystemCapacityRequest {
    pub request: FilesystemCapacityRequest,
    pub scope_layers: Vec<Vec<crate::WorkdirToolScopeRule>>,
}

impl CheckedFilesystemCapacityRequest {
    pub fn new(request: FilesystemCapacityRequest) -> Self {
        Self {
            request,
            scope_layers: Vec::new(),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), WorkdirError> {
        crate::checkout::validate_path(&self.request.path)?;
        if self.scope_layers.len() > 16
            || self.scope_layers.iter().map(Vec::len).sum::<usize>() > 256
            || self.scope_layers.iter().any(Vec::is_empty)
        {
            return Err(WorkdirError::InvalidArgument(
                "filesystem capacity scope exceeds provider bounds".into(),
            ));
        }
        for layer in &self.scope_layers {
            for rule in layer {
                crate::checkout::validate_path(&rule.target)?;
            }
        }
        Ok(())
    }
}
