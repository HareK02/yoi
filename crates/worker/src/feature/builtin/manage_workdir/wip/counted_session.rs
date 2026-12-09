//! Count checkout observation and read execution entries separately from live authorization.
//! This wrapper surrounds the authorized Local session; entries do not prove metadata or byte access.
use super::ContentClient;
use std::sync::{Arc, atomic::Ordering};
use workdir::*;

#[derive(Debug)]
pub(super) struct CountedSession {
    pub inner: WorkdirSessionHandle,
    pub client: Arc<ContentClient>,
}

#[async_trait::async_trait]
impl WorkdirSession for CountedSession {
    fn workdir(&self) -> &Workdir {
        self.inner.workdir()
    }
    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.inner.capabilities()
    }
    fn environment(&self) -> WorkdirSessionEnvironment {
        self.inner.environment()
    }
    fn attachment_connection_id(&self) -> Option<&str> {
        self.inner.attachment_connection_id()
    }
    async fn stat(&self, r: StatRequest) -> Result<StatResult, WorkdirError> {
        self.inner.stat(r).await
    }
    async fn read(&self, r: ReadRequest) -> Result<ReadResult, WorkdirError> {
        self.inner.read(r).await
    }
    async fn write(&self, r: WriteRequest) -> Result<WriteResult, WorkdirError> {
        self.inner.write(r).await
    }
    async fn edit(&self, r: EditRequest) -> Result<EditResult, WorkdirError> {
        self.inner.edit(r).await
    }
    async fn list(&self, r: ListRequest) -> Result<ListResult, WorkdirError> {
        self.inner.list(r).await
    }
    async fn glob(&self, r: GlobRequest) -> Result<GlobResult, WorkdirError> {
        self.inner.glob(r).await
    }
    async fn grep(&self, r: GrepRequest) -> Result<GrepResult, WorkdirError> {
        self.inner.grep(r).await
    }
    async fn start_command(&self, r: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        self.inner.start_command(r).await
    }
    async fn command_status(&self, r: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        self.inner.command_status(r).await
    }
    async fn command_output(&self, r: CommandOutputRequest) -> Result<CommandOutput, WorkdirError> {
        self.inner.command_output(r).await
    }
    async fn cancel_command(&self, r: CommandHandle) -> Result<(), WorkdirError> {
        self.inner.cancel_command(r).await
    }
    async fn checkout_search(
        &self,
        r: CheckoutSearchRequest,
    ) -> Result<CheckoutSearchResult, WorkdirError> {
        self.inner.checkout_search(r).await
    }
    async fn checkout_observe(&self, r: WorkdirPath) -> Result<CheckoutObservation, WorkdirError> {
        self.client
            .content_observations
            .fetch_add(1, Ordering::SeqCst);
        self.inner.checkout_observe(r).await
    }
    async fn checkout_execute(&self, r: CheckoutRequest) -> Result<CheckoutResult, WorkdirError> {
        if matches!(
            &r.operation,
            CheckoutOperation::Read { .. } | CheckoutOperation::ReadBytes { .. }
        ) {
            self.client.content_reads.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.checkout_execute(r).await
    }
    async fn close(&self) -> Result<(), WorkdirError> {
        self.inner.close().await
    }
}
