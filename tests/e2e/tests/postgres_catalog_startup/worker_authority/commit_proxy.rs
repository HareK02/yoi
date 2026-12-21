//! One-shot response loss on the validation Server's private plaintext PG socket.

use super::*;
use std::io;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::oneshot,
    task::{JoinHandle, JoinSet},
};

pub(super) const COMMIT_MARKER: &str = "worker-authority fixture finalization commit";

pub(super) struct CommitProxy {
    config: PathBuf,
    task: JoinHandle<()>,
    dropped: oneshot::Receiver<()>,
    _dir: tempfile::TempDir,
}

impl CommitProxy {
    pub(super) fn start(f: &WorkerProduct) -> Self {
        let pg = f.pg.config();
        let [Host::Unix(socket)] = pg.get_hosts() else {
            panic!("expected a private PG fixture socket");
        };
        let socket_name = format!(".s.PGSQL.{}", pg.get_ports()[0]);
        let upstream = socket.join(&socket_name);
        let dir = tempfile::Builder::new()
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir()
            .unwrap();
        let listener = UnixListener::bind(dir.path().join(socket_name)).unwrap();
        let mut document: toml::Table = fs::read_to_string(&f.config).unwrap().parse().unwrap();
        document.insert(
            "socket_dir".into(),
            toml::Value::String(dir.path().to_str().unwrap().into()),
        );
        let config = f.config.with_file_name("commit-fault.toml");
        fs::write(&config, document.to_string()).unwrap();

        let (notice, dropped) = oneshot::channel();
        let notice = std::sync::Arc::new(std::sync::Mutex::new(Some(notice)));
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (client, _) = accepted.unwrap();
                        connections.spawn(relay(client, upstream.clone(), notice.clone()));
                    }
                    Some(finished) = connections.join_next() => {
                        if let Err(error) = finished.unwrap() {
                            assert!(matches!(error.kind(), io::ErrorKind::UnexpectedEof
                                | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset), "PG fixture relay: {error}");
                        }
                    }
                }
            }
        });
        Self {
            config,
            task,
            dropped,
            _dir: dir,
        }
    }

    pub(super) fn config(&self) -> &Path {
        &self.config
    }

    pub(super) async fn assert_dropped(&mut self) {
        tokio::time::timeout(WAIT, &mut self.dropped)
            .await
            .expect("PostgreSQL did not complete the marked COMMIT")
            .expect("PG relay ended before withholding the COMMIT response");
    }
}

impl Drop for CommitProxy {
    fn drop(&mut self) {
        self.task.abort(); // Dropping the JoinSet also cancels all relays.
    }
}

async fn relay(
    client: UnixStream,
    upstream: PathBuf,
    notice: std::sync::Arc<std::sync::Mutex<Option<oneshot::Sender<()>>>>,
) -> io::Result<()> {
    let (mut pg_read, mut pg_write) = UnixStream::connect(upstream).await?.into_split();
    let (mut client_read, mut client_write) = client.into_split();
    let server_messages = async {
        let mut marked = false;
        loop {
            // Untagged startup messages are frontend-only. Validation disables TLS,
            // so Authentication through ReadyForQuery all use this frame shape.
            let tag = pg_read.read_u8().await?;
            let size = pg_read.read_u32().await?;
            if !(4..=16 * 1024 * 1024).contains(&size) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid PG frame length",
                ));
            }
            let mut body = vec![0; size as usize - 4];
            pg_read.read_exact(&mut body).await?;
            match tag {
                b'N' if body
                    .split(|byte| *byte == 0)
                    .any(|field| field.strip_prefix(b"M") == Some(COMMIT_MARKER.as_bytes())) =>
                {
                    marked = true
                }
                b'C' if marked && body == b"COMMIT\0" => {
                    if let Some(dropped) = notice.lock().unwrap().take() {
                        // PostgreSQL sent CommandComplete. Forward neither that frame
                        // nor ReadyForQuery: the client sees only a transport failure.
                        let _ = dropped.send(());
                        return Ok(());
                    }
                }
                b'Z' => marked = false,
                _ => {}
            }
            client_write.write_u8(tag).await?;
            client_write.write_u32(size).await?;
            client_write.write_all(&body).await?;
        }
    };
    tokio::select! {
        result = server_messages => result,
        result = tokio::io::copy(&mut client_read, &mut pg_write) => result.map(|_| ()),
    }
}
