//! The real Bash collector owns pacing and cancellation, not a sleeping provider.
//! Every page here is immediately ready. Paused time and explicit future polling
//! separate repeated empty observations from output readiness and caller lifetime.

use super::*;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::task::Poll;
use std::time::Duration;

#[derive(Debug, Default)]
pub(super) struct Pages {
    requests: Mutex<Vec<(tokio::time::Instant, CommandOutputRequest)>>,
    observed: tokio::sync::Notify,
    output_ready: AtomicBool,
    terminals: AtomicUsize,
}

impl Pages {
    pub(super) fn read(&self, request: CommandOutputRequest, cancelled: bool) -> CommandOutput {
        let mut requests = self.requests.lock().unwrap();
        // A pacing mutation must fail finitely, not starve Tokio's clock forever.
        assert!(
            requests.len() < 64,
            "immediate empty reads exceeded the spin bound"
        );
        assert_eq!(request.handle, CommandHandle("owned".into()));
        assert!(request.wait);
        let cursor = request.cursor;
        requests.push((tokio::time::Instant::now(), request));
        drop(requests);
        self.observed.notify_one();
        let mut page = CommandOutput {
            chunks: vec![],
            next_cursor: cursor,
            terminal: None,
        };
        if cancelled {
            assert_eq!(cursor, 0);
            page.terminal = Some(terminal(CommandStatus::Cancelled, 0, 0, None));
        } else if self.output_ready.load(Ordering::SeqCst) {
            let (stream, bytes) = match cursor {
                0 => (CommandStream::Stdout, b"done".to_vec()),
                4 => (CommandStream::Stderr, b"err".to_vec()),
                _ => panic!("unexpected output cursor {cursor}"),
            };
            page.next_cursor += bytes.len() as u64;
            page.chunks.push(CommandByteChunk {
                sequence: cursor,
                offset: 0,
                stream,
                bytes,
            });
            if cursor == 4 {
                page.terminal = Some(terminal(CommandStatus::Completed, 4, 3, Some(7)));
            }
        }
        if page.terminal.is_some() {
            self.terminals.fetch_add(1, Ordering::SeqCst);
        }
        page
    }
}

pub(super) fn terminal(
    status: CommandStatus,
    stdout: u64,
    stderr: u64,
    exit: Option<i32>,
) -> CommandTerminal {
    CommandTerminal {
        status,
        exit_code: exit,
        signal: None,
        process_failure: None,
        output_collection: CommandOutputCollection::Complete,
        resource_outcome: Some(CommandResourceOutcome::Unconfined),
        stdout_bytes: stdout,
        stderr_bytes: stderr,
        stdout_delivered_bytes: stdout,
        stderr_delivered_bytes: stderr,
        truncation_reason: None,
    }
}

fn fixture() -> (tempfile::TempDir, Arc<Provider>, Arc<Pages>, BashTool) {
    let pages = Arc::new(Pages::default());
    let (root, provider, bash) =
        super::fixture_with_output(900, OutputMode::Immediate(pages.clone()));
    (root, provider, pages, bash)
}

async fn pending<F: Future>(mut execution: Pin<&mut F>) {
    assert!(
        poll_fn(|cx| Poll::Ready(execution.as_mut().poll(cx)))
            .await
            .is_pending(),
        "silent execution completed before output or cancellation"
    );
}

async fn first_empty<F: Future>(pages: &Pages, mut execution: Pin<&mut F>) {
    tokio::select! {
        biased;
        _ = &mut execution => panic!("silent execution unexpectedly completed"),
        _ = pages.observed.notified() => {}
    }
    assert_eq!(pages.requests.lock().unwrap().len(), 1);
}

async fn paced_empty<F: Future>(pages: &Pages, mut execution: Pin<&mut F>) {
    let before = pages.requests.lock().unwrap().len();
    tokio::time::advance(Duration::from_millis(5)).await;
    pending(execution.as_mut()).await;
    assert_eq!(
        pages.requests.lock().unwrap().len(),
        before,
        "empty reads were not paced"
    );
    tokio::time::advance(Duration::from_millis(10)).await;
    pending(execution).await;
    assert_eq!(pages.requests.lock().unwrap().len(), before + 1);
}

async fn assert_polling_stopped(provider: &Provider, pages: &Pages, bash: &BashTool) {
    // Cleanup is allowed one independent terminal observation after cancel. Only
    // after that owner releases registration must polling be permanently stopped.
    for _ in 0..16 {
        if bash.state.lock().unwrap().active.is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(bash.state.lock().unwrap().active.is_empty());
    assert_eq!(pages.terminals.load(Ordering::SeqCst), 1);
    assert_eq!(provider.starts.load(Ordering::SeqCst), 1);
    let reads = provider.reads.load(Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(1)).await;
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        provider.reads.load(Ordering::SeqCst),
        reads,
        "polling continued after terminal cleanup"
    );
}

#[tokio::test(start_paused = true)]
async fn immediate_empty_pages_are_paced_and_keep_cursor_until_output_terminal() {
    let (_root, provider, pages, bash) = fixture();
    let mut execution = Box::pin(bash.execute_result(
        r#"{"cwd":".","command":"quiet then output","timeout":900}"#,
        Default::default(),
    ));
    first_empty(&pages, execution.as_mut()).await;
    for _ in 0..3 {
        paced_empty(&pages, execution.as_mut()).await;
    }
    {
        let requests = pages.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests.iter().all(|(_, request)| request.cursor == 0));
        assert!(
            requests
                .windows(2)
                .all(|pair| pair[1].0 - pair[0].0 >= Duration::from_millis(10))
        );
    }
    pages.output_ready.store(true, Ordering::SeqCst);
    tokio::time::advance(Duration::from_millis(15)).await;
    let result = execution.await.unwrap();
    assert_eq!(result.stdout_preview, "done");
    assert_eq!(result.stderr_preview, "err");
    assert!(!result.preview_omitted);
    assert!(!result.cancelled);
    assert_eq!(result.metadata.terminal.exit_code, Some(7));
    let cursors = pages
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|(_, r)| r.cursor)
        .collect::<Vec<_>>();
    assert_eq!(cursors, [0, 0, 0, 0, 0, 4]);
    assert_eq!(provider.cancels.load(Ordering::SeqCst), 0);
    assert_polling_stopped(&provider, &pages, &bash).await;
}

#[tokio::test(start_paused = true)]
async fn dropping_immediate_empty_polling_cancels_drains_and_stops_reads() {
    let (_root, provider, pages, bash) = fixture();
    let mut execution = Box::pin(bash.execute_result(
        r#"{"cwd":".","command":"quiet until cancelled","timeout":900}"#,
        Default::default(),
    ));
    first_empty(&pages, execution.as_mut()).await;
    paced_empty(&pages, execution.as_mut()).await;
    drop(execution);
    tokio::time::timeout(Duration::from_secs(1), provider.cancelled.notified())
        .await
        .unwrap();
    assert_eq!(provider.cancels.load(Ordering::SeqCst), 1);
    assert_polling_stopped(&provider, &pages, &bash).await;
}

#[tokio::test(start_paused = true)]
async fn cancelling_immediate_empty_polling_observes_terminal_and_stops_reads() {
    let (_root, provider, pages, bash) = fixture();
    let ctx = agen::tool::ToolExecutionContext::default();
    let call_id = ctx.call_id.clone();
    let mut execution = Box::pin(bash.execute_result(
        r#"{"cwd":".","command":"quiet until cancelled","timeout":900}"#,
        ctx,
    ));
    first_empty(&pages, execution.as_mut()).await;
    paced_empty(&pages, execution.as_mut()).await;
    bash.cancel(&call_id).await.unwrap();
    tokio::time::advance(Duration::from_millis(15)).await;
    let result = execution.await.unwrap();
    assert!(result.cancelled);
    assert_eq!(
        result.metadata.terminal.status,
        Some(CommandStatus::Cancelled)
    );
    assert_eq!(provider.cancels.load(Ordering::SeqCst), 1);
    assert_polling_stopped(&provider, &pages, &bash).await;
}
