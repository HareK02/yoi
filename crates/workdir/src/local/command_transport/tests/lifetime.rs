//! Virtual clocks substitute elapsed time; the production supervisor, byte pump,
//! transport, terminal fence and cancellation remain connected. OS wait is gated.
use super::*;
use tokio::io::AsyncWriteExt;

fn request(wait: bool) -> CommandOutputRequest {
    CommandOutputRequest {
        handle: CommandHandle("long-lived".into()),
        cursor: 0,
        limit: 64,
        wait,
    }
}

async fn virtual_command(timeout_secs: u64) -> (LocalCommand, Gate, tokio::io::DuplexStream) {
    let ready = Gate::default();
    let process = FaultProcess {
        ready: ready.clone(),
        exited: Gate::default(),
        wait_error: None,
    };
    let (writer, reader) = tokio::io::duplex(64);
    let (started, started_rx) = tokio::sync::oneshot::channel();
    let command = start_with(
        "long-lived".into(),
        CommandTelemetry::new(),
        Vec::new(),
        move |cancel, sender| async move {
            let _ = started.send(());
            supervise(
                process,
                reader,
                &b""[..],
                timeout_secs,
                64,
                "long-lived",
                &CommandTelemetry::new(),
                cancel,
                &sender,
            )
            .await
        },
    );
    started_rx.await.unwrap();
    (command, ready, writer)
}

#[tokio::test(start_paused = true)]
async fn healthy_empty_observations_do_not_timeout_a_command_running_beyond_600_seconds() {
    let (command, ready, mut writer) = virtual_command(900).await;
    for _ in 0..3 {
        let before = tokio::time::Instant::now();
        let page = command
            .transport
            .lock()
            .await
            .read(&request(true))
            .await
            .unwrap();
        assert_eq!(
            tokio::time::Instant::now() - before,
            crate::COMMAND_READ_WAIT
        );
        assert!(page.chunks.is_empty());
        assert!(page.terminal.is_none());
        assert_eq!(page.next_cursor, 0);
        assert!(command.status.borrow().is_none());
    }
    tokio::time::advance(Duration::from_secs(601)).await;
    assert!(!command.task.is_finished());
    assert!(command.status.borrow().is_none());
    writer.write_all(b"late output").await.unwrap();
    drop(writer);
    ready.open();
    command.task.await.unwrap();
    let mut transport = command.transport.lock().await;
    let first = transport.read(&request(true)).await.unwrap();
    assert_eq!(
        stream_bytes(&first.chunks, CommandStream::Stdout),
        b"late output"
    );
    // The same cursor after empty observations now returns bytes, then retains
    // those bytes across an intentionally lost response until acknowledged.
    assert_eq!(transport.read(&request(true)).await.unwrap(), first);
    let terminal = transport
        .read(&CommandOutputRequest {
            cursor: first.next_cursor,
            ..request(true)
        })
        .await
        .unwrap()
        .terminal
        .unwrap();
    assert_eq!(terminal.status, CommandStatus::Completed);
    assert_eq!(terminal.exit_code, Some(0));
    assert_eq!(
        terminal.output_collection,
        CommandOutputCollection::Complete
    );
}

#[tokio::test(start_paused = true)]
async fn command_deadline_after_600_seconds_remains_finite_despite_healthy_reads() {
    let (command, _ready, writer) = virtual_command(900).await;
    // EOF does not mean process exit: the production supervisor keeps its timer.
    drop(writer);
    tokio::time::advance(Duration::from_secs(899)).await;
    assert!(command.status.borrow().is_none());
    let page = command
        .transport
        .lock()
        .await
        .read(&request(false))
        .await
        .unwrap();
    assert!(page.terminal.is_none());
    tokio::time::advance(Duration::from_secs(1)).await;
    command.task.await.unwrap();
    let page = command
        .transport
        .lock()
        .await
        .read(&request(true))
        .await
        .unwrap();
    assert_eq!(
        page.terminal.as_ref().unwrap().status,
        CommandStatus::TimedOut
    );
    assert_eq!(
        command
            .transport
            .lock()
            .await
            .read(&request(true))
            .await
            .unwrap(),
        page
    );
}

#[tokio::test(start_paused = true)]
async fn cancelled_command_has_bounded_final_drain_when_an_inherited_pipe_never_closes() {
    let (command, _ready, _writer) = virtual_command(crate::MAX_COMMAND_TIMEOUT_SECS).await;
    command.cancel.send(true).unwrap();
    command.task.await.unwrap();
    let page = command
        .transport
        .lock()
        .await
        .read(&request(true))
        .await
        .unwrap();
    let terminal = page.terminal.unwrap();
    assert_eq!(terminal.status, CommandStatus::Cancelled);
    assert_eq!(
        terminal.output_collection,
        CommandOutputCollection::Incomplete {
            failure: CommandFailure {
                stage: CommandFailureStage::OutputDrain,
                reason: CommandIoErrorKind::TimedOut,
                os_code: None,
            },
        }
    );
}

#[tokio::test]
async fn invalid_lifetimes_are_rejected_before_local_process_admission() {
    let harness = Harness::new();
    for seconds in [0, crate::MAX_COMMAND_TIMEOUT_SECS + 1, u64::MAX] {
        assert!(matches!(
            harness
                .session
                .start_command(Harness::request("touch must-not-start", seconds, 0,))
                .await,
            Err(WorkdirError::InvalidArgument(_))
        ));
    }
    assert!(!harness._root.path().join("must-not-start").exists());
    assert!(harness.session.inner.commands.lock().await.is_empty());
}

#[tokio::test]
async fn dropping_last_session_retains_cleanup_owner_until_process_is_reaped() {
    let harness = Harness::new();
    let handle = harness
        .start("printf ready; exec tail -f /dev/null", 900)
        .await;
    let first = harness.page(&handle, 0, 5).await;
    assert_eq!(stream_bytes(&first.chunks, CommandStream::Stdout), b"ready");
    let mut status = harness.session.inner.commands.lock().await[&handle.0]
        .status
        .clone();
    drop(harness);
    tokio::time::timeout(Duration::from_secs(5), async {
        while status.borrow().is_none() {
            status.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        status.borrow().as_ref().unwrap().status,
        CommandStatus::Cancelled
    );
}
