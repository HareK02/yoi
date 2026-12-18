//! File dispatch shared by regular Tools and native checkout.
//!
//! Targets with validators use provider checked execution; others use regular session operations.
//! Post-operation validators come from the same execution response, not a later stat.
//! Only known checked rejections map to `checkout_stale`, `checkout_denied`, `checkout_invalid`,
//! or `checkout_unavailable`. Ambiguous IO/transport failures and explicit OutcomeUnknown do not
//! imply nonexecution. Invalid read-only responses mean retrieval failure; invalid mutation
//! responses mean unknown outcomes.
use workdir::failure::WorkdirFailureOperation as Operation;
use workdir::{
    CheckoutOperation, CheckoutOutput, CheckoutRequest, ContentHash, EditRequest, EditResult,
    ReadRequest, ReadResult, WorkdirPath, WorkdirSessionHandle, WriteRequest, WriteResult,
};

use crate::{WorkdirToolError, workdir_error::CheckoutCode};

pub(crate) struct FileTarget {
    pub session: WorkdirSessionHandle,
    pub path: WorkdirPath,
    pub validator: Option<Vec<u8>>,
}

impl FileTarget {
    async fn checked(
        &self,
        operation: CheckoutOperation,
    ) -> Result<(CheckoutOutput, Option<Vec<u8>>), WorkdirToolError> {
        let failure_operation = match &operation {
            CheckoutOperation::Read { .. } => Operation::Read,
            CheckoutOperation::ReadBytes { .. } => Operation::ReadBytes,
            CheckoutOperation::Edit { .. } => Operation::Edit,
            CheckoutOperation::Write { .. } | CheckoutOperation::Create { .. } => Operation::Write,
        };
        let result = self
            .session
            .checkout_execute(CheckoutRequest {
                target: self.path.clone(),
                validator: self
                    .validator
                    .clone()
                    .expect("checked dispatch requires validator"),
                operation,
            })
            .await
            .map_err(|error| checked_error_for(failure_operation, error))?;
        Ok((result.output, Some(result.observation.validator)))
    }

    pub async fn read(
        &self,
        offset: usize,
        limit: usize,
        max_bytes: usize,
    ) -> Result<(ReadResult, Option<Vec<u8>>), WorkdirToolError> {
        if self.validator.is_some() {
            let (output, validator) = self
                .checked(CheckoutOperation::Read {
                    offset,
                    limit,
                    max_bytes,
                })
                .await?;
            match output {
                CheckoutOutput::Read(result) => Ok((result, validator)),
                _ => Err(readonly_result_error("Read")),
            }
        } else {
            let result = self
                .session
                .read(ReadRequest {
                    path: self.path.clone(),
                    offset,
                    limit,
                    max_bytes,
                })
                .await
                .map_err(|error| WorkdirToolError::operation(Operation::Read, error))?;
            Ok((result, None))
        }
    }

    pub async fn edit(
        &self,
        old_string: String,
        new_string: String,
        replace_all: bool,
        expected_hash: ContentHash,
    ) -> Result<(EditResult, Option<Vec<u8>>), WorkdirToolError> {
        if self.validator.is_some() {
            let (output, validator) = self
                .checked(CheckoutOperation::Edit {
                    old_string,
                    new_string,
                    replace_all,
                    expected_hash,
                })
                .await?;
            match output {
                CheckoutOutput::Edit(result) => Ok((result, validator)),
                _ => Err(unknown_result("Edit")),
            }
        } else {
            let result = self
                .session
                .edit(EditRequest {
                    path: self.path.clone(),
                    old_string,
                    new_string,
                    replace_all,
                    expected_hash,
                })
                .await
                .map_err(|error| WorkdirToolError::operation(Operation::Edit, error))?;
            Ok((result, None))
        }
    }

    pub async fn write(
        &self,
        content: Vec<u8>,
        expected_hash: Option<ContentHash>,
        create_path: Option<WorkdirPath>,
    ) -> Result<(WriteResult, Option<Vec<u8>>), WorkdirToolError> {
        if self.validator.is_some() {
            let operation = match create_path {
                Some(path) => CheckoutOperation::Create { path, content },
                None => CheckoutOperation::Write {
                    content,
                    expected_hash: expected_hash
                        .expect("existing checkout Write requires prior read"),
                },
            };
            let (output, validator) = self.checked(operation).await?;
            match output {
                CheckoutOutput::Write(result) => Ok((result, validator)),
                _ => Err(unknown_result("Write/Create")),
            }
        } else {
            let result = self
                .session
                .write(WriteRequest {
                    path: self.path.clone(),
                    content,
                    expected_hash,
                })
                .await
                .map_err(|error| WorkdirToolError::operation(Operation::Write, error))?;
            Ok((result, None))
        }
    }
}

pub(crate) fn checked_error(error: workdir::WorkdirError) -> WorkdirToolError {
    checked_error_for(Operation::CheckoutExecute, error)
}

pub(crate) fn checked_error_for(
    operation: Operation,
    error: workdir::WorkdirError,
) -> WorkdirToolError {
    use workdir::WorkdirError;
    let code = match error.classification_source() {
        WorkdirError::HostAuthorizationContext { .. }
        | WorkdirError::DenialContext { .. }
        | WorkdirError::FailureContext { .. }
        | WorkdirError::OperationContext { .. } => {
            unreachable!("diagnostic context unwrapped")
        }
        WorkdirError::Conflict(_) | WorkdirError::NotFound(_) => CheckoutCode::CheckoutStale,
        WorkdirError::Denied { .. }
        | WorkdirError::OutOfScope { .. }
        | WorkdirError::ReadOnly { .. }
        | WorkdirError::Unsupported { .. }
        | WorkdirError::UnsupportedOperation { .. }
        | WorkdirError::SymlinkOutOfScope { .. }
        | WorkdirError::SymlinkDirectoryNotTraversed { .. } => CheckoutCode::CheckoutDenied,
        WorkdirError::InvalidArgument { .. }
        | WorkdirError::InvalidPath { .. }
        | WorkdirError::UnknownCommand { .. }
        | WorkdirError::RelativePath { .. }
        | WorkdirError::BrokenSymlink { .. }
        | WorkdirError::SymlinkTargetIsDirectory { .. }
        | WorkdirError::IsDirectory { .. }
        | WorkdirError::InvalidGlob { .. }
        | WorkdirError::InvalidRegex { .. } => CheckoutCode::CheckoutInvalid,
        WorkdirError::NotDispatched => CheckoutCode::CheckoutNotDispatched,
        WorkdirError::Unavailable(_)
            if error.host_authorization().is_some_and(|diagnostic| {
                diagnostic.classification
                    == workdir::authorization::HostAuthorizationClassification::Unavailable
            }) =>
        {
            CheckoutCode::CheckoutNotDispatched
        }
        WorkdirError::Unavailable { .. } | WorkdirError::SessionClosed => {
            CheckoutCode::CheckoutUnavailable
        }
        // IO/transport failures may arrive after effects have begun. Do not infer
        // no-effects from their text or strip explicit OutcomeUnknown evidence.
        WorkdirError::Io { .. }
        | WorkdirError::Transport { .. }
        | WorkdirError::OutcomeUnknown { .. }
        | WorkdirError::OperationFailed => {
            return WorkdirToolError::operation(operation, error);
        }
    };
    WorkdirToolError::checked(operation, error, Some(code))
}

pub(crate) fn readonly_result_error(operation: &str) -> WorkdirToolError {
    checked_error(workdir::WorkdirError::Unavailable(format!(
        "provider returned an invalid readonly checkout {operation} result"
    )))
}

fn unknown_result(operation: &str) -> WorkdirToolError {
    checked_error(
        workdir::WorkdirError::OutcomeUnknown(format!(
            "provider returned wrong checkout {operation} result after mutation"
        ))
        .with_failure_reason(workdir::WorkdirFailureReason::OperationResultMismatch),
    )
}
