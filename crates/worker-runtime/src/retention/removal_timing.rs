//! Local elapsed times, not additive accounting: runtime_storage_total contains the
//! other stages. An end event only means the scope ended, including on error,
//! early return or cancellation; it never attests successful removal.

use super::WorkerRetentionExecutionRequest;
use std::time::Instant;

pub(crate) struct Stage<'a> {
    request: &'a WorkerRetentionExecutionRequest,
    stage: &'a str,
    started: Instant,
}

impl<'a> Stage<'a> {
    pub(crate) fn start(request: &'a WorkerRetentionExecutionRequest, stage: &'a str) -> Self {
        let guard = Self {
            request,
            stage,
            started: Instant::now(),
        };
        guard.emit("start", 0);
        guard
    }

    fn emit(&self, boundary: &str, elapsed_ms: u64) {
        tracing::info!(
            target: "yoi::worker_removal_timing",
            event = "worker_removal_timing",
            component = "runtime",
            boundary,
            stage = self.stage,
            operation_id = %self.request.operation_id,
            workspace_id = %self.request.workspace_id,
            runtime_id = %self.request.source_runtime_id,
            worker_id = %self.request.worker_id,
            elapsed_ms,
        );
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        self.emit(
            "end",
            self.started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        );
    }
}
