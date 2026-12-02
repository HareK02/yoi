#[cfg(test)]
mod tests;

use std::future::Future;
use std::time::Duration;

use client::Client;
use client::transport::Socket;
use protocol::Event;
use tokio::sync::mpsc;

pub(super) enum Delivery {
    Event(Event),
    Unavailable(String),
}

/// One selected Session, not a second command client. Dropping selection cancels
/// connection establishment, the reader and queued deliveries together.
pub(super) struct SelectedWorkerSubscription {
    pub session_id: String,
    incoming: mpsc::Receiver<Delivery>,
    task: tokio::task::JoinHandle<()>,
}

impl SelectedWorkerSubscription {
    pub fn connect<S, F>(session_id: String, connect: F) -> Self
    where
        S: Socket + Send + 'static,
        F: Future<Output = Result<Client<S>, String>> + Send + 'static,
    {
        let (outgoing, incoming) = mpsc::channel(32);
        let selected_id = session_id.clone();
        let task = tokio::spawn(async move {
            let result = async {
                let mut client = tokio::time::timeout(Duration::from_secs(10), connect)
                    .await
                    .map_err(|_| "child connection timed out".to_owned())??;
                let first = tokio::time::timeout(Duration::from_secs(10), client.next_event())
                    .await
                    .map_err(|_| "child snapshot timed out".to_owned())?
                    .map_err(|error| error.to_string())?;
                match first {
                    Some(event @ Event::InternalWorkerSnapshot { .. }) => {
                        if let Event::InternalWorkerSnapshot { snapshot } = &event {
                            if snapshot.worker.session_id != selected_id {
                                return Err("selected snapshot has another saved Session identity"
                                    .to_owned());
                            }
                        }
                        if outgoing.send(Delivery::Event(event)).await.is_err() {
                            return Ok(());
                        }
                    }
                    Some(Event::Error { message, .. }) => return Err(message),
                    None => return Err("child connection closed before snapshot".to_owned()),
                    _ => return Err("expected selected InternalWorkerSnapshot".to_owned()),
                }
                loop {
                    match client
                        .next_event()
                        .await
                        .map_err(|error| error.to_string())?
                    {
                        Some(event) => {
                            if outgoing.send(Delivery::Event(event)).await.is_err() {
                                return Ok(());
                            }
                        }
                        None => return Err("child connection closed".to_owned()),
                    }
                }
            }
            .await;
            if let Err(error) = result {
                let _ = outgoing.send(Delivery::Unavailable(error)).await;
            }
        });
        Self {
            session_id,
            incoming,
            task,
        }
    }

    pub fn try_next(&mut self) -> Option<Delivery> {
        self.incoming.try_recv().ok()
    }

    pub async fn next(&mut self) -> Delivery {
        match self.incoming.recv().await {
            Some(delivery) => delivery,
            // Failure is reported once. A closed child must neither spin the
            // console loop nor disconnect the independently readable parent.
            None => std::future::pending().await,
        }
    }
}

impl Drop for SelectedWorkerSubscription {
    fn drop(&mut self) {
        self.task.abort();
    }
}
