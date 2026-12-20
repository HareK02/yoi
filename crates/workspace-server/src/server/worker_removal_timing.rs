use super::RuntimeWorkerRef;
use std::time::Instant;

// Scope exit is not a success receipt. Totals include nested stages and must not
// be added to them. This guard also observes early returns and dropped futures.
pub(super) struct WorkerRemovalTiming {
    started: Instant,
    workspace_id: String,
    worker: RuntimeWorkerRef,
    operation_id: Option<String>,
    stage: &'static str,
}

impl WorkerRemovalTiming {
    pub(super) fn new(
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        operation_id: Option<&str>,
        stage: &'static str,
    ) -> Self {
        let timing = Self {
            started: Instant::now(),
            workspace_id: workspace_id.to_owned(),
            worker: worker.clone(),
            operation_id: operation_id.map(str::to_owned),
            stage,
        };
        timing.emit("start");
        timing
    }

    pub(super) fn bind_operation(&mut self, operation_id: &str) {
        self.operation_id = Some(operation_id.to_owned());
    }

    pub(super) fn phase(&self, stage: &'static str) -> Self {
        Self::new(
            &self.workspace_id,
            &self.worker,
            self.operation_id.as_deref(),
            stage,
        )
    }

    pub(super) fn measure<T>(&self, stage: &'static str, work: impl FnOnce() -> T) -> T {
        let _timing = self.phase(stage);
        work()
    }

    fn emit(&self, boundary: &'static str) {
        tracing::info!(
            target: "yoi::worker_removal_timing",
            event = "worker_removal_timing",
            component = "server",
            boundary,
            stage = self.stage,
            workspace_id = %self.workspace_id,
            runtime_id = %self.worker.runtime_id,
            worker_id = %self.worker.worker_id,
            operation_id = self.operation_id.as_deref(),
            elapsed_ms = self.started.elapsed().as_secs_f64() * 1_000.0,
            "Worker removal timing"
        );
    }
}

impl Drop for WorkerRemovalTiming {
    fn drop(&mut self) {
        self.emit("end");
    }
}
