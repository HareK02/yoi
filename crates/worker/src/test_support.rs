//! Shared real Session log/reopen fixture for model-facing Tool results.
#[path = "../../../tests/support/tool_result.rs"]
mod tool_result;

pub(crate) use tool_result::reopen_result;
