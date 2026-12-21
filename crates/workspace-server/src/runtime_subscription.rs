use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use protocol::subscription::{
    EventSubscriptionSelector, SubscriptionEvent, SubscriptionEventPayload, SubscriptionFrame,
    SubscriptionFramePayload, SubscriptionId, SubscriptionRejectionCode, SubscriptionRequest,
    SubscriptionRequestId, SubscriptionResponse, SubscriptionSnapshot, SubscriptionTerminationCode,
};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{client_async_tls_with_config, connect_async_with_config};

use crate::hosts::{RemoteRuntimeConfig, resolve_strict_remote_runtime_endpoint};

const DOWNSTREAM_QUEUE_CAPACITY: usize = 256;
const RECONNECT_DELAY: Duration = Duration::from_millis(100);

type RuntimeSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Debug, thiserror::Error)]
pub enum RuntimeSubscriptionBrokerError {
    #[error("unknown Runtime {0:?}")]
    UnknownRuntime(String),
    #[error("Runtime subscription broker command channel closed")]
    Closed,
}

#[derive(Clone, Debug)]
pub enum BrokerSubscriptionEvent {
    Snapshot {
        snapshot: SubscriptionSnapshot,
        method_lease: Option<SubscriptionRequestId>,
    },
    Event {
        payload: SubscriptionEventPayload,
    },
    Disconnected {
        message: String,
    },
    Rejected {
        code: SubscriptionRejectionCode,
        message: String,
    },
    Closed {
        code: SubscriptionTerminationCode,
        message: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeSubscriptionBrokerStatus {
    pub connected: bool,
    pub desired_selectors: usize,
    pub upstream_subscriptions: usize,
}

/// Invalidated at the sender, independently of the bounded delivery queue.
#[derive(Clone, Debug)]
pub(crate) struct ObservationFreshness(Arc<AtomicBool>);

impl ObservationFreshness {
    pub(crate) fn is_current(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

pub(crate) struct ObservationDelivery {
    pub(crate) event: BrokerSubscriptionEvent,
    pub(crate) freshness: Option<ObservationFreshness>,
}

#[derive(Debug)]
struct DownstreamSender {
    queue: mpsc::Sender<ObservationDelivery>,
    track_freshness: bool,
    freshness: Option<ObservationFreshness>,
}

impl DownstreamSender {
    fn invalidate(&mut self) {
        if let Some(freshness) = self.freshness.take() {
            freshness.0.store(false, Ordering::Release);
        }
    }

    fn try_send(&mut self, event: BrokerSubscriptionEvent) -> Result<(), ()> {
        if self.track_freshness {
            match event {
                BrokerSubscriptionEvent::Snapshot { .. } => {
                    self.invalidate();
                    self.freshness = Some(ObservationFreshness(Arc::new(AtomicBool::new(true))));
                }
                BrokerSubscriptionEvent::Event { .. } => {}
                _ => self.invalidate(),
            }
        }
        if self
            .queue
            .try_send(ObservationDelivery {
                event,
                freshness: self.freshness.clone(),
            })
            .is_err()
        {
            self.invalidate();
            return Err(());
        }
        Ok(())
    }
}

impl Drop for DownstreamSender {
    fn drop(&mut self) {
        self.invalidate();
    }
}

fn downstream_channel(
    track_freshness: bool,
) -> (DownstreamSender, mpsc::Receiver<ObservationDelivery>) {
    let (queue, receiver) = mpsc::channel(DOWNSTREAM_QUEUE_CAPACITY);
    (
        DownstreamSender {
            queue,
            track_freshness,
            freshness: None,
        },
        receiver,
    )
}

pub struct BrokerSubscription {
    downstream_id: u64,
    runtime_id: String,
    selector: EventSubscriptionSelector,
    receiver: mpsc::Receiver<ObservationDelivery>,
    track_freshness: bool,
    commands: mpsc::UnboundedSender<Command>,
    method_lease: Option<SubscriptionRequestId>,
}

impl BrokerSubscription {
    pub fn runtime_id(&self) -> &str {
        &self.runtime_id
    }
    pub fn selector(&self) -> &EventSubscriptionSelector {
        &self.selector
    }
    pub async fn recv(&mut self) -> Option<BrokerSubscriptionEvent> {
        loop {
            if let Some(ObservationDelivery { event, .. }) = self.receiver.recv().await {
                if let BrokerSubscriptionEvent::Snapshot { method_lease, .. } = &event {
                    if self.method_lease.is_none() {
                        self.method_lease = method_lease.clone();
                    }
                }
                return Some(event);
            }
            if self.restart().is_err() {
                return None;
            }
        }
    }

    /// A missed queue is an explicit loss boundary, not transparent replay.
    /// Check closure before and after receive so queued stale deltas don't
    /// postpone recovery merely because the sender has already been dropped.
    pub(crate) async fn recv_observation(&mut self) -> Option<ObservationDelivery> {
        if self.receiver.is_closed() {
            return None;
        }
        let delivery = self.receiver.recv().await?;
        (!self.receiver.is_closed()).then_some(delivery)
    }

    pub(crate) async fn send_method(&self, method: protocol::Method) -> Result<(), ()> {
        let lease = self.method_lease.clone().ok_or(())?;
        let (reply, response) = tokio::sync::oneshot::channel();
        self.commands
            .send(Command::Method {
                downstream_id: self.downstream_id,
                lease,
                method,
                reply,
            })
            .map_err(|_| ())?;
        response.await.map_err(|_| ())?
    }

    pub(crate) fn restart(&mut self) -> Result<(), RuntimeSubscriptionBrokerError> {
        self.commands
            .send(Command::Unsubscribe(self.downstream_id))
            .map_err(|_| RuntimeSubscriptionBrokerError::Closed)?;
        let (events, receiver) = downstream_channel(self.track_freshness);
        self.commands
            .send(Command::Subscribe {
                downstream_id: self.downstream_id,
                selector: self.selector.clone(),
                events,
            })
            .map_err(|_| RuntimeSubscriptionBrokerError::Closed)?;
        self.receiver = receiver;
        Ok(())
    }
}

impl Drop for BrokerSubscription {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Unsubscribe(self.downstream_id));
    }
}

#[derive(Clone)]
struct Registration {
    generation: u64,
    commands: mpsc::UnboundedSender<Command>,
    status: Arc<RwLock<RuntimeSubscriptionBrokerStatus>>,
}

#[derive(Clone)]
pub struct RuntimeSubscriptionBroker {
    workspace_id: Arc<str>,
    next_generation: Arc<AtomicU64>,
    next_downstream: Arc<AtomicU64>,
    registrations: Arc<RwLock<HashMap<String, Registration>>>,
    #[cfg(test)]
    embedded_tasks: Arc<std::sync::Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>,
}

impl RuntimeSubscriptionBroker {
    pub fn new(workspace_id: impl Into<String>) -> Self {
        Self {
            workspace_id: Arc::from(workspace_id.into()),
            next_generation: Arc::new(AtomicU64::new(1)),
            next_downstream: Arc::new(AtomicU64::new(1)),
            registrations: Arc::new(RwLock::new(HashMap::new())),
            #[cfg(test)]
            embedded_tasks: Arc::default(),
        }
    }

    pub fn register_remote_runtime(&self, config: RemoteRuntimeConfig) -> u64 {
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let (commands, receiver) = mpsc::unbounded_channel();
        let status = Arc::new(RwLock::new(RuntimeSubscriptionBrokerStatus::default()));
        let registration = Registration {
            generation,
            commands: commands.clone(),
            status: status.clone(),
        };
        let previous = self
            .registrations
            .write()
            .expect("broker registry poisoned")
            .insert(config.runtime_id.clone(), registration);
        if let Some(previous) = previous {
            let _ = previous.commands.send(Command::Shutdown(generation));
        }
        tokio::spawn(run_connection(
            config,
            self.workspace_id.to_string(),
            generation,
            receiver,
            status,
        ));
        generation
    }

    pub fn register_embedded_runtime(
        &self,
        runtime_id: impl Into<String>,
        runtime: worker_runtime::Runtime,
    ) -> u64 {
        let runtime_id = runtime_id.into();
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let (commands, receiver) = mpsc::unbounded_channel();
        let status = Arc::new(RwLock::new(RuntimeSubscriptionBrokerStatus {
            connected: true,
            ..Default::default()
        }));
        let previous = self
            .registrations
            .write()
            .expect("broker registry poisoned")
            .insert(
                runtime_id.clone(),
                Registration {
                    generation,
                    commands: commands.clone(),
                    status: status.clone(),
                },
            );
        if let Some(previous) = previous {
            let _ = previous.commands.send(Command::Shutdown(generation));
        }
        #[cfg(test)]
        let task_runtime_id = runtime_id.clone();
        let _task = tokio::spawn(run_embedded_connection(
            runtime_id,
            runtime,
            self.workspace_id.to_string(),
            generation,
            receiver,
            status,
        ));
        #[cfg(test)]
        self.embedded_tasks
            .lock()
            .expect("embedded broker tasks poisoned")
            .insert(task_runtime_id, _task);
        generation
    }

    // Cold-reopen fixtures must await the actual task owning the Runtime clone.
    // Sending Shutdown or draining downstream projection work is not that join.
    #[cfg(test)]
    pub(crate) async fn unregister_embedded_runtime_and_join_for_test(&self, runtime_id: &str) {
        let task = self
            .embedded_tasks
            .lock()
            .expect("embedded broker tasks poisoned")
            .remove(runtime_id)
            .expect("current embedded broker task must exist");
        self.unregister_runtime(runtime_id);
        task.await
            .expect("embedded broker task failed during shutdown");
    }

    pub fn unregister_runtime(&self, runtime_id: &str) {
        if let Some(registration) = self
            .registrations
            .write()
            .expect("broker registry poisoned")
            .remove(runtime_id)
        {
            let _ = registration
                .commands
                .send(Command::Shutdown(registration.generation.saturating_add(1)));
        }
    }

    pub fn runtime_ids(&self) -> Vec<String> {
        let mut runtime_ids = self
            .registrations
            .read()
            .expect("broker registry poisoned")
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        runtime_ids.sort();
        runtime_ids
    }

    pub fn status(&self, runtime_id: &str) -> Option<RuntimeSubscriptionBrokerStatus> {
        let status = self
            .registrations
            .read()
            .expect("broker registry poisoned")
            .get(runtime_id)?
            .status
            .clone();
        Some(status.read().expect("broker status poisoned").clone())
    }

    pub fn subscribe(
        &self,
        runtime_id: &str,
        selector: EventSubscriptionSelector,
    ) -> Result<BrokerSubscription, RuntimeSubscriptionBrokerError> {
        self.subscribe_with_freshness(runtime_id, selector, false)
    }

    pub(crate) fn subscribe_worker_observations(
        &self,
        runtime_id: &str,
    ) -> Result<BrokerSubscription, RuntimeSubscriptionBrokerError> {
        self.subscribe_with_freshness(runtime_id, EventSubscriptionSelector::RuntimeWorkers, true)
    }

    fn subscribe_with_freshness(
        &self,
        runtime_id: &str,
        selector: EventSubscriptionSelector,
        track_freshness: bool,
    ) -> Result<BrokerSubscription, RuntimeSubscriptionBrokerError> {
        selector
            .validate()
            .map_err(|_| RuntimeSubscriptionBrokerError::Closed)?;
        let registration = self
            .registrations
            .read()
            .expect("broker registry poisoned")
            .get(runtime_id)
            .cloned()
            .ok_or_else(|| {
                RuntimeSubscriptionBrokerError::UnknownRuntime(runtime_id.to_string())
            })?;
        let downstream_id = self.next_downstream.fetch_add(1, Ordering::Relaxed);
        let (events, receiver) = downstream_channel(track_freshness);
        let initial_events = (!track_freshness).then(|| events.queue.clone());
        registration
            .commands
            .send(Command::Subscribe {
                downstream_id,
                selector: selector.clone(),
                events,
            })
            .map_err(|_| RuntimeSubscriptionBrokerError::Closed)?;
        let initial_status = registration
            .status
            .read()
            .expect("broker status poisoned")
            .clone();
        if !initial_status.connected
            && let Some(initial_events) = initial_events
        {
            let _ = initial_events.try_send(ObservationDelivery {
                event: BrokerSubscriptionEvent::Disconnected {
                    message: "Runtime subscription connection is not currently available"
                        .to_string(),
                },
                freshness: None,
            });
        }
        Ok(BrokerSubscription {
            downstream_id,
            runtime_id: runtime_id.to_string(),
            selector,
            receiver,
            track_freshness,
            commands: registration.commands,
            method_lease: None,
        })
    }
}

#[derive(Debug)]
enum Command {
    Method {
        downstream_id: u64,
        lease: SubscriptionRequestId,
        method: protocol::Method,
        reply: tokio::sync::oneshot::Sender<Result<(), ()>>,
    },
    Subscribe {
        downstream_id: u64,
        selector: EventSubscriptionSelector,
        events: DownstreamSender,
    },
    Unsubscribe(u64),
    Shutdown(u64),
}

struct SelectorState {
    downstreams: HashMap<u64, DownstreamSender>,
    upstream_id: Option<SubscriptionId>,
    pending: bool,
    snapshot: Option<SubscriptionSnapshot>,
    replay_bytes: usize,
    lease: Option<SubscriptionRequestId>,
    waiting: HashMap<u64, DownstreamSender>,
    refreshing: bool,
}
impl SelectorState {
    fn new() -> Self {
        Self {
            downstreams: HashMap::new(),
            upstream_id: None,
            pending: false,
            snapshot: None,
            replay_bytes: 0,
            lease: None,
            waiting: HashMap::new(),
            refreshing: false,
        }
    }
}

struct State {
    runtime_id: String,
    generation: u64,
    next_request: u64,
    selectors: HashMap<EventSubscriptionSelector, SelectorState>,
    downstream_index: HashMap<u64, EventSubscriptionSelector>,
    pending: HashMap<SubscriptionRequestId, EventSubscriptionSelector>,
    upstream_index: HashMap<SubscriptionId, EventSubscriptionSelector>,
    pending_methods: HashMap<SubscriptionRequestId, (u64, SubscriptionId, SubscriptionRequestId)>,
    pending_refresh: HashMap<SubscriptionRequestId, EventSubscriptionSelector>,
}
impl State {
    fn new(runtime_id: String, generation: u64) -> Self {
        Self {
            runtime_id,
            generation,
            next_request: 1,
            selectors: HashMap::new(),
            downstream_index: HashMap::new(),
            pending: HashMap::new(),
            upstream_index: HashMap::new(),
            pending_methods: HashMap::new(),
            pending_refresh: HashMap::new(),
        }
    }
    fn request_id(&mut self) -> SubscriptionRequestId {
        let id = self.next_request;
        self.next_request = self.next_request.saturating_add(1);
        SubscriptionRequestId::new(format!("server-{}-{id}", self.generation)).unwrap()
    }
    fn disconnected(&mut self, message: String) {
        self.pending.clear();
        self.pending_methods.clear();
        self.pending_refresh.clear();
        self.upstream_index.clear();
        for selector in self.selectors.values_mut() {
            selector.upstream_id = None;
            selector.pending = false;
            selector.snapshot = None;
            selector.lease = None;
            selector.refreshing = false;
            selector.downstreams.extend(selector.waiting.drain());
            broadcast(
                &mut selector.downstreams,
                BrokerSubscriptionEvent::Disconnected {
                    message: message.clone(),
                },
            );
        }
    }
}

struct EmbeddedEntry {
    lifetime: u64,
    downstreams: HashMap<u64, DownstreamSender>,
    snapshot: Option<SubscriptionSnapshot>,
    replay_bytes: usize,
    methods: Option<worker_runtime::protocol_subscription::RuntimeProtocolMethods>,
    refresh: mpsc::Sender<()>,
    waiting: HashMap<u64, DownstreamSender>,
    refreshing: bool,
    task: tokio::task::JoinHandle<()>,
}

enum EmbeddedUpdate {
    Snapshot {
        selector: EventSubscriptionSelector,
        lifetime: u64,
        snapshot: SubscriptionSnapshot,
    },
    Event {
        selector: EventSubscriptionSelector,
        lifetime: u64,
        payload: SubscriptionEventPayload,
    },
    Closed {
        selector: EventSubscriptionSelector,
        lifetime: u64,
        code: SubscriptionTerminationCode,
        message: String,
    },
}

async fn start_embedded_subscription(
    runtime: &worker_runtime::Runtime,
    runtime_id: &str,
    workspace_id: &str,
    selector: EventSubscriptionSelector,
    lifetime: u64,
    updates: mpsc::UnboundedSender<EmbeddedUpdate>,
) -> Result<
    (
        SubscriptionSnapshot,
        Option<worker_runtime::protocol_subscription::RuntimeProtocolMethods>,
        mpsc::Sender<()>,
        tokio::task::JoinHandle<()>,
    ),
    worker_runtime::error::RuntimeError,
> {
    let capture_runtime = runtime.clone();
    let capture_scope = matches!(selector, EventSubscriptionSelector::WorkerProtocol { .. })
        .then(|| worker_runtime::RuntimeWorkspaceScope::new(workspace_id, "embedded-backend"));
    let capture_selector = selector.clone();
    let mut subscription = tokio::task::spawn_blocking(move || {
        worker_runtime::protocol_subscription::RuntimeMultiplexedSubscription::open(
            capture_runtime,
            capture_scope,
            capture_selector,
        )
    })
    .await
    .map_err(|error| {
        worker_runtime::error::RuntimeError::InvalidRequest(format!(
            "subscription capture unavailable: {error}"
        ))
    })??;
    let methods = subscription.methods();
    let snapshot = project_snapshot_runtime(subscription.snapshot().clone(), runtime_id);
    let task_runtime_id = runtime_id.to_string();
    let (refresh, mut refresh_receiver) = mpsc::channel(1);
    let task = tokio::spawn(async move {
        loop {
            let update = tokio::select! {
                update = subscription.recv() => update,
                signal = refresh_receiver.recv() => {
                    if signal.is_none() { return; }
                    match subscription.refresh().await {
                        Ok(snapshot) => { let _ = updates.send(EmbeddedUpdate::Snapshot { selector: selector.clone(), lifetime, snapshot: project_snapshot_runtime(snapshot, &task_runtime_id) }); }
                        Err(error) => { let _ = updates.send(EmbeddedUpdate::Closed { selector, lifetime, code: SubscriptionTerminationCode::ResourceGone, message: error.to_string() }); return; }
                    }
                    continue;
                }
            };
            match update {
                Ok(update) => {
                    let payload = project_payload_runtime(update, &task_runtime_id);
                    if updates
                        .send(EmbeddedUpdate::Event {
                            selector: selector.clone(),
                            lifetime,
                            payload,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                Err(worker_runtime::RuntimeSubscriptionRecvError::Lagged) => {
                    let _ = updates.send(EmbeddedUpdate::Closed {
                        selector,
                        lifetime,
                        code: SubscriptionTerminationCode::Lagged,
                        message: "embedded Runtime subscription lagged; resubscribing from a fresh snapshot".to_string(),
                    });
                    return;
                }
                Err(worker_runtime::RuntimeSubscriptionRecvError::Closed) => {
                    let _ = updates.send(EmbeddedUpdate::Closed {
                        selector,
                        lifetime,
                        code: SubscriptionTerminationCode::ServerShutdown,
                        message: "embedded Runtime subscription closed".to_string(),
                    });
                    return;
                }
            }
        }
    });
    Ok((snapshot, methods, refresh, task))
}

async fn run_embedded_connection(
    runtime_id: String,
    runtime: worker_runtime::Runtime,
    workspace_id: String,
    generation: u64,
    mut commands: mpsc::UnboundedReceiver<Command>,
    status: Arc<RwLock<RuntimeSubscriptionBrokerStatus>>,
) {
    let (updates, mut update_receiver) = mpsc::unbounded_channel();
    let mut entries = HashMap::<EventSubscriptionSelector, EmbeddedEntry>::new();
    let mut downstream_index = HashMap::<u64, EventSubscriptionSelector>::new();
    let mut next_lifetime = 1_u64;
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Subscribe { downstream_id, selector, mut events }) => {
                    downstream_index.insert(downstream_id, selector.clone());
                    if let Some(entry) = entries.get_mut(&selector) {
                        if entry.snapshot.is_none() {
                            entry.waiting.insert(downstream_id, events);
                            if !entry.refreshing { entry.refreshing = true; let _ = entry.refresh.try_send(()); }
                            continue;
                        }
                        let _ = events.try_send(BrokerSubscriptionEvent::Snapshot {
                            snapshot: entry.snapshot.clone().expect("cached snapshot available"),
                            method_lease: Some(SubscriptionRequestId::new(format!("embedded-{}", entry.lifetime)).unwrap()),
                        });
                        entry.downstreams.insert(downstream_id, events);
                    } else {
                        let lifetime = next_lifetime;
                        next_lifetime = next_lifetime.saturating_add(1);
                        match start_embedded_subscription(
                            &runtime,
                            &runtime_id,
                            &workspace_id,
                            selector.clone(),
                            lifetime,
                            updates.clone(),
                        ).await {
                            Ok((snapshot, methods, refresh, task)) => {
                                let _ = events.try_send(BrokerSubscriptionEvent::Snapshot {
                                    snapshot: snapshot.clone(),
                                    method_lease: Some(SubscriptionRequestId::new(format!("embedded-{lifetime}")).unwrap()),
                                });
                                entries.insert(
                                    selector,
                                    EmbeddedEntry {
                                        lifetime,
                                        downstreams: HashMap::from([(downstream_id, events)]),
                                        snapshot: Some(snapshot),
                                        replay_bytes: 0,
                                        methods,
                                        refresh,
                                        waiting: HashMap::new(),
                                        refreshing: false,
                                        task,
                                    },
                                );
                            }
                            Err(error) => {
                                let _ = events.try_send(BrokerSubscriptionEvent::Rejected {
                                    code: SubscriptionRejectionCode::UnsupportedSelector,
                                    message: error.to_string(),
                                });
                            }
                        }
                    }
                }
                Some(Command::Method { downstream_id, lease, method, reply }) => {
                    let entry = downstream_index.get(&downstream_id).and_then(|selector| entries.get(selector));
                    let dispatcher = entry.filter(|entry| lease.as_str() == format!("embedded-{}", entry.lifetime)).and_then(|entry| entry.methods.clone());
                    // Direct replies belong to the selected shared subscription too.
                    let result = match dispatcher {
                        Some(dispatcher) => match dispatcher.send(method).await {
                            Ok(replies) => {
                                let selector = downstream_index.get(&downstream_id).unwrap().clone();
                                let entry = entries.get_mut(&selector).unwrap();
                                if let EventSubscriptionSelector::WorkerProtocol { worker_id, .. } = selector {
                                    for event in replies {
                                        let payload = SubscriptionEventPayload::WorkerProtocol { worker_id: worker_id.clone(), event };
                                        if let Some(sender) = entry.downstreams.get_mut(&downstream_id) { let _ = sender.try_send(BrokerSubscriptionEvent::Event { payload }); }
                                    }
                                }
                                Ok(())
                            },
                            Err(_) => Err(()),
                        },
                        None => Err(()),
                    };
                    let _ = reply.send(result);
                }
                Some(Command::Unsubscribe(id)) => {
                    if let Some(selector) = downstream_index.remove(&id) {
                        let empty = entries.get_mut(&selector).is_some_and(|entry| { entry.downstreams.remove(&id); entry.waiting.remove(&id); entry.downstreams.is_empty() && entry.waiting.is_empty() });
                        if empty { if let Some(entry) = entries.remove(&selector) { entry.task.abort(); } }
                    }
                }
                Some(Command::Shutdown(replacement)) => {
                    for entry in entries.values_mut() {
                        broadcast(&mut entry.downstreams, BrokerSubscriptionEvent::Closed { code: SubscriptionTerminationCode::ServerShutdown, message: format!("embedded Runtime registration {generation} was replaced by {replacement}") });
                        entry.task.abort();
                    }
                    return;
                }
                None => return,
            },
            update = update_receiver.recv() => {
                let Some(update) = update else { return; };
                match update {
                    EmbeddedUpdate::Snapshot { selector, lifetime, snapshot } => {
                        if let Some(entry) = entries.get_mut(&selector).filter(|entry| entry.lifetime == lifetime) {
                            entry.snapshot = Some(snapshot.clone()); entry.replay_bytes = 0; entry.refreshing = false;
                            entry.downstreams.extend(entry.waiting.drain());
                            broadcast(&mut entry.downstreams, BrokerSubscriptionEvent::Snapshot { snapshot, method_lease: Some(SubscriptionRequestId::new(format!("embedded-{lifetime}")).unwrap()) });
                        }
                    }
                    EmbeddedUpdate::Event { selector, lifetime, payload } => {
                        if let Some(entry) = entries
                            .get_mut(&selector)
                            .filter(|entry| entry.lifetime == lifetime)
                        {
                            apply_event_to_cached_snapshot(&mut entry.snapshot, &mut entry.replay_bytes, &payload);
                            broadcast(&mut entry.downstreams, BrokerSubscriptionEvent::Event { payload });
                        }
                    }
                    EmbeddedUpdate::Closed { selector, lifetime, code, message } => {
                        if !entries
                            .get(&selector)
                            .is_some_and(|entry| entry.lifetime == lifetime)
                        {
                            continue;
                        }
                        let Some(mut entry) = entries.remove(&selector) else { continue; };
                        entry.downstreams.extend(entry.waiting.drain());
                        broadcast(
                            &mut entry.downstreams,
                            BrokerSubscriptionEvent::Closed { code, message },
                        );
                        if entry.downstreams.is_empty() {
                            continue;
                        }
                        let new_lifetime = next_lifetime;
                        next_lifetime = next_lifetime.saturating_add(1);
                        match start_embedded_subscription(
                            &runtime,
                            &runtime_id,
                            &workspace_id,
                            selector.clone(),
                            new_lifetime,
                            updates.clone(),
                        ).await {
                            Ok((snapshot, methods, refresh, task)) => {
                                broadcast(
                                    &mut entry.downstreams,
                                    BrokerSubscriptionEvent::Snapshot {
                                        snapshot: snapshot.clone(),
                                        method_lease: Some(SubscriptionRequestId::new(format!("embedded-{new_lifetime}")).unwrap()),
                                    },
                                );
                                entry.snapshot = Some(snapshot);
                                entry.replay_bytes = 0;
                                entry.methods = methods;
                                entry.refresh = refresh;
                                entry.refreshing = false;
                                entry.downstreams.extend(entry.waiting.drain());
                                entry.task = task;
                                entry.lifetime = new_lifetime;
                                entries.insert(selector, entry);
                            }
                            Err(error) => {
                                broadcast(
                                    &mut entry.downstreams,
                                    BrokerSubscriptionEvent::Rejected {
                                        code: SubscriptionRejectionCode::Internal,
                                        message: error.to_string(),
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
        *status.write().expect("broker status poisoned") = RuntimeSubscriptionBrokerStatus {
            connected: true,
            desired_selectors: entries.len(),
            upstream_subscriptions: entries.len(),
        };
    }
}

fn apply_event_to_cached_snapshot(
    snapshot: &mut Option<SubscriptionSnapshot>,
    replay_bytes: &mut usize,
    payload: &SubscriptionEventPayload,
) {
    let Some(current) = snapshot.as_mut() else {
        return;
    };
    match (current, payload) {
        (
            SubscriptionSnapshot::Workers { workers },
            SubscriptionEventPayload::WorkerUpserted { worker },
        ) => {
            if let Some(existing) = workers
                .iter_mut()
                .find(|existing| existing.worker_id == worker.worker_id)
            {
                *existing = worker.clone();
            } else {
                workers.push(worker.clone());
            }
        }
        (
            SubscriptionSnapshot::Workers { workers },
            SubscriptionEventPayload::WorkerRemoved { worker_id, .. },
        ) => workers.retain(|worker| worker.worker_id != *worker_id),
        (
            SubscriptionSnapshot::WorkerProtocol { events, .. },
            SubscriptionEventPayload::WorkerProtocol { event, .. },
        ) => {
            // A later subscriber replays the exact snapshot/live prefix before joining
            // live fanout. Do not invent a partial reducer for transient protocol events.
            let event_bytes = serde_json::to_vec(event).map_or(usize::MAX, |value| value.len());
            if events.len() >= 257 || (*replay_bytes).saturating_add(event_bytes) > 4 * 1024 * 1024
            {
                *snapshot = None;
            } else {
                *replay_bytes += event_bytes;
                events.push(event.clone());
            }
        }
        _ => {}
    }
}

fn project_snapshot_runtime(
    mut snapshot: SubscriptionSnapshot,
    runtime_id: &str,
) -> SubscriptionSnapshot {
    if let SubscriptionSnapshot::Workers { workers } = &mut snapshot {
        for worker in workers {
            worker.runtime_id = Some(runtime_id.to_string());
        }
    }
    snapshot
}

fn project_payload_runtime(
    mut payload: SubscriptionEventPayload,
    runtime_id: &str,
) -> SubscriptionEventPayload {
    match &mut payload {
        SubscriptionEventPayload::WorkerUpserted { worker } => {
            worker.runtime_id = Some(runtime_id.to_string());
        }
        SubscriptionEventPayload::WorkerRemoved {
            runtime_id: projected_runtime_id,
            ..
        } => {
            *projected_runtime_id = Some(runtime_id.to_string());
        }
        _ => {}
    }
    payload
}

async fn run_connection(
    config: RemoteRuntimeConfig,
    workspace_id: String,
    generation: u64,
    mut commands: mpsc::UnboundedReceiver<Command>,
    status: Arc<RwLock<RuntimeSubscriptionBrokerStatus>>,
) {
    let mut state = State::new(config.runtime_id.clone(), generation);
    let mut disconnect_notified = false;
    loop {
        update_status(&status, &state, false);
        let connecting = connect_runtime(&config, &workspace_id);
        tokio::pin!(connecting);
        let connection = loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(Command::Shutdown(replacement)) => { close_all(&mut state, replacement); return; }
                    Some(command) => { apply_offline(&mut state, command); update_status(&status, &state, false); }
                    None => return,
                },
                connected = &mut connecting => break connected,
            }
        };
        let mut socket = match connection {
            Ok(socket) => socket,
            Err(error) => {
                if !disconnect_notified {
                    state.disconnected(error);
                    disconnect_notified = true;
                }
                tokio::time::sleep(RECONNECT_DELAY).await;
                continue;
            }
        };
        if resubscribe_all(&mut socket, &mut state).await.is_err() {
            state.disconnected("failed to restore Runtime subscriptions".into());
            disconnect_notified = true;
            tokio::time::sleep(RECONNECT_DELAY).await;
            continue;
        }
        update_status(&status, &state, true);
        let reason = loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(Command::Shutdown(replacement)) => { let _ = socket.close(None).await; close_all(&mut state, replacement); return; }
                    Some(command) => if apply_online(&mut socket, &mut state, command).await.is_err() { break "failed to apply Runtime subscription command".into(); },
                    None => return,
                },
                message = socket.next() => match message {
                    Some(Ok(Message::Text(text))) => match serde_json::from_str::<SubscriptionFrame>(text.as_str()) {
                        Ok(frame) if frame.validate().is_ok() => if handle_frame(&mut socket, &mut state, frame).await.is_err() { break "invalid Runtime subscription transition".into(); },
                        _ => break "Runtime returned an invalid subscription frame".into(),
                    },
                    Some(Ok(Message::Ping(value))) => if socket.send(Message::Pong(value)).await.is_err() { break "Runtime pong failed".into(); },
                    Some(Ok(Message::Pong(_))) => {},
                    Some(Ok(Message::Close(_))) | None => break "Runtime subscription connection closed".into(),
                    Some(Ok(Message::Binary(_) | Message::Frame(_))) => break "Runtime returned a non-text subscription frame".into(),
                    Some(Err(error)) => break format!("Runtime subscription connection failed: {error}"),
                }
            }
            update_status(&status, &state, true);
        };
        state.disconnected(reason);
        disconnect_notified = true;
        update_status(&status, &state, false);
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}

fn apply_offline(state: &mut State, command: Command) {
    match command {
        Command::Subscribe {
            downstream_id,
            selector,
            events,
        } => {
            state
                .downstream_index
                .insert(downstream_id, selector.clone());
            state
                .selectors
                .entry(selector)
                .or_insert_with(SelectorState::new)
                .downstreams
                .insert(downstream_id, events);
        }
        Command::Method { reply, .. } => {
            let _ = reply.send(Err(()));
        }
        Command::Unsubscribe(id) => remove_downstream(state, id),
        Command::Shutdown(_) => unreachable!(),
    }
}

async fn apply_online(
    socket: &mut RuntimeSocket,
    state: &mut State,
    command: Command,
) -> Result<(), ()> {
    match command {
        Command::Subscribe {
            downstream_id,
            selector,
            mut events,
        } => {
            state
                .downstream_index
                .insert(downstream_id, selector.clone());
            let entry = state
                .selectors
                .entry(selector.clone())
                .or_insert_with(SelectorState::new);
            if let Some(snapshot) = &entry.snapshot {
                let _ = events.try_send(BrokerSubscriptionEvent::Snapshot {
                    snapshot: snapshot.clone(),
                    method_lease: entry.lease.clone(),
                });
                entry.downstreams.insert(downstream_id, events);
            } else if entry.upstream_id.is_some() {
                entry.waiting.insert(downstream_id, events);
                if !entry.refreshing {
                    entry.refreshing = true;
                    let subscription_id = entry.upstream_id.clone().unwrap();
                    let request_id = state.request_id();
                    state
                        .pending_refresh
                        .insert(request_id.clone(), selector.clone());
                    send_frame(
                        socket,
                        SubscriptionFrame::new(SubscriptionFramePayload::Request(
                            SubscriptionRequest::RefreshEvents {
                                request_id,
                                subscription_id,
                            },
                        )),
                    )
                    .await?;
                }
            } else {
                entry.downstreams.insert(downstream_id, events);
                if !entry.pending {
                    send_subscribe(socket, state, selector).await?;
                }
            }
        }
        Command::Method {
            downstream_id,
            lease,
            method,
            reply,
        } => {
            let entry = state
                .downstream_index
                .get(&downstream_id)
                .and_then(|selector| state.selectors.get(selector));
            let target = entry
                .filter(|entry| entry.lease.as_ref() == Some(&lease))
                .and_then(|entry| entry.upstream_id.clone());
            let Some(subscription_id) = target else {
                let _ = reply.send(Err(()));
                return Ok(());
            };
            if state.pending_methods.len() >= DOWNSTREAM_QUEUE_CAPACITY {
                let _ = reply.send(Err(()));
                return Ok(());
            }
            let request_id = state.request_id();
            state.pending_methods.insert(
                request_id.clone(),
                (downstream_id, subscription_id.clone(), lease),
            );
            let input_source = match &method {
                protocol::Method::SubmitTracked { source, .. }
                | protocol::Method::SubmitIfIdle { source, .. }
                | protocol::Method::NotifyTracked { source, .. } => Some(source.clone()),
                _ => None,
            };
            let result = send_frame(
                socket,
                SubscriptionFrame::new(SubscriptionFramePayload::Request(
                    SubscriptionRequest::WorkerProtocolMethod {
                        request_id,
                        subscription_id,
                        method,
                        input_source,
                    },
                )),
            )
            .await;
            let failed = result.is_err();
            let _ = reply.send(result);
            if failed {
                return Err(());
            }
        }
        Command::Unsubscribe(id) => {
            let selector = state.downstream_index.get(&id).cloned();
            remove_downstream(state, id);
            if let Some(selector) = selector {
                maybe_unsubscribe(socket, state, selector).await?;
            }
        }
        Command::Shutdown(_) => unreachable!(),
    }
    Ok(())
}

async fn resubscribe_all(socket: &mut RuntimeSocket, state: &mut State) -> Result<(), ()> {
    let selectors = state
        .selectors
        .iter()
        .filter(|(_, value)| !value.downstreams.is_empty())
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    for selector in selectors {
        send_subscribe(socket, state, selector).await?;
    }
    Ok(())
}

async fn send_subscribe(
    socket: &mut RuntimeSocket,
    state: &mut State,
    selector: EventSubscriptionSelector,
) -> Result<(), ()> {
    let request_id = state.request_id();
    send_frame(
        socket,
        SubscriptionFrame::new(SubscriptionFramePayload::Request(
            SubscriptionRequest::SubscribeEvents {
                request_id: request_id.clone(),
                selector: selector.clone(),
            },
        )),
    )
    .await?;
    state.selectors.get_mut(&selector).unwrap().lease = Some(request_id.clone());
    state.pending.insert(request_id, selector.clone());
    state.selectors.get_mut(&selector).unwrap().pending = true;
    Ok(())
}

async fn maybe_unsubscribe(
    socket: &mut RuntimeSocket,
    state: &mut State,
    selector: EventSubscriptionSelector,
) -> Result<(), ()> {
    let Some(entry) = state.selectors.get(&selector) else {
        return Ok(());
    };
    if !entry.downstreams.is_empty() || !entry.waiting.is_empty() {
        return Ok(());
    }
    if let Some(subscription_id) = entry.upstream_id.clone() {
        let request_id = state.request_id();
        send_frame(
            socket,
            SubscriptionFrame::new(SubscriptionFramePayload::Request(
                SubscriptionRequest::UnsubscribeEvents {
                    request_id,
                    subscription_id: subscription_id.clone(),
                },
            )),
        )
        .await?;
        state.upstream_index.remove(&subscription_id);
        state.selectors.remove(&selector);
    } else if !entry.pending {
        state.selectors.remove(&selector);
    }
    Ok(())
}

async fn handle_frame(
    socket: &mut RuntimeSocket,
    state: &mut State,
    frame: SubscriptionFrame,
) -> Result<(), ()> {
    match frame.payload {
        SubscriptionFramePayload::Response(SubscriptionResponse::Subscribed {
            request_id,
            subscription_id,
            selector,
            snapshot,
        }) => {
            if state.pending.remove(&request_id) != Some(selector.clone()) {
                return Err(());
            }
            let snapshot = project_snapshot_runtime(snapshot, &state.runtime_id);
            let entry = state.selectors.get_mut(&selector).ok_or(())?;
            entry.pending = false;
            entry.upstream_id = Some(subscription_id.clone());
            entry.snapshot = Some(snapshot.clone());
            entry.replay_bytes = 0;
            state
                .upstream_index
                .insert(subscription_id, selector.clone());
            broadcast(
                &mut entry.downstreams,
                BrokerSubscriptionEvent::Snapshot {
                    snapshot,
                    method_lease: entry.lease.clone(),
                },
            );
            if entry.downstreams.is_empty() {
                maybe_unsubscribe(socket, state, selector).await?;
            }
        }
        SubscriptionFramePayload::Response(SubscriptionResponse::WorkerProtocolMethodResult {
            request_id,
            subscription_id,
            events,
        }) => {
            route_method_result(state, request_id, subscription_id, events);
        }
        SubscriptionFramePayload::Response(SubscriptionResponse::SnapshotRefreshed {
            request_id,
            subscription_id,
            snapshot,
        }) => {
            let Some(selector) = state.pending_refresh.remove(&request_id) else {
                return Ok(());
            };
            let Some(entry) = state
                .selectors
                .get_mut(&selector)
                .filter(|entry| entry.upstream_id.as_ref() == Some(&subscription_id))
            else {
                return Ok(());
            };
            snapshot.validate_for_selector(&selector).map_err(|_| ())?;
            let snapshot = project_snapshot_runtime(snapshot, &state.runtime_id);
            entry.snapshot = Some(snapshot.clone());
            entry.replay_bytes = 0;
            entry.refreshing = false;
            entry.downstreams.extend(entry.waiting.drain());
            broadcast(
                &mut entry.downstreams,
                BrokerSubscriptionEvent::Snapshot {
                    snapshot,
                    method_lease: entry.lease.clone(),
                },
            );
        }
        SubscriptionFramePayload::Response(SubscriptionResponse::Unsubscribed { .. }) => {}
        SubscriptionFramePayload::Response(SubscriptionResponse::SubscriptionRejected {
            request_id,
            code,
            message,
            ..
        }) => {
            if let Some((_, subscription_id, _)) = state.pending_methods.get(&request_id).cloned() {
                route_method_result(
                    state,
                    request_id,
                    subscription_id,
                    vec![protocol::Event::Error {
                        message,
                        code: protocol::ErrorCode::InvalidRequest,
                    }],
                );
                return Ok(());
            }
            if let Some(selector) = state.pending_refresh.remove(&request_id) {
                if let Some(entry) = state.selectors.get_mut(&selector) {
                    entry.refreshing = false;
                    broadcast(
                        &mut entry.waiting,
                        BrokerSubscriptionEvent::Rejected { code, message },
                    );
                    entry.waiting.clear();
                }
                return Ok(());
            }
            if let Some(selector) = state.pending.remove(&request_id) {
                if let Some(mut entry) = state.selectors.remove(&selector) {
                    broadcast(
                        &mut entry.downstreams,
                        BrokerSubscriptionEvent::Rejected { code, message },
                    );
                }
            }
        }
        SubscriptionFramePayload::Event(SubscriptionEvent::Event {
            subscription_id,
            payload,
        }) => {
            let Some(selector) = state.upstream_index.get(&subscription_id).cloned() else {
                return Ok(());
            };
            payload.validate_for_selector(&selector).map_err(|_| ())?;
            let payload = project_payload_runtime(payload, &state.runtime_id);
            let entry = state.selectors.get_mut(&selector).ok_or(())?;
            apply_event_to_cached_snapshot(&mut entry.snapshot, &mut entry.replay_bytes, &payload);
            broadcast(
                &mut entry.downstreams,
                BrokerSubscriptionEvent::Event { payload },
            );
        }
        SubscriptionFramePayload::Event(SubscriptionEvent::SubscriptionClosed {
            subscription_id,
            code,
            message,
        }) => {
            let Some(selector) = state.upstream_index.remove(&subscription_id) else {
                return Ok(());
            };
            state
                .pending_refresh
                .retain(|_, selected| selected != &selector);
            state
                .pending_methods
                .retain(|_, (_, selected, _)| selected != &subscription_id);
            let should_resubscribe = if let Some(entry) = state.selectors.get_mut(&selector) {
                entry.refreshing = false;
                entry.downstreams.extend(entry.waiting.drain());
                entry.upstream_id = None;
                entry.snapshot = None;
                broadcast(
                    &mut entry.downstreams,
                    BrokerSubscriptionEvent::Closed { code, message },
                );
                !entry.downstreams.is_empty()
            } else {
                false
            };
            if should_resubscribe {
                send_subscribe(socket, state, selector).await?;
            }
        }
        SubscriptionFramePayload::MessagingRequest(_)
        | SubscriptionFramePayload::MessagingResponse(_)
        | SubscriptionFramePayload::MessagingEvent(_)
        | SubscriptionFramePayload::Request(_)
        | SubscriptionFramePayload::WorkerProtocol(_) => {
            return Err(());
        }
    }
    Ok(())
}

fn route_method_result(
    state: &mut State,
    request_id: SubscriptionRequestId,
    subscription_id: SubscriptionId,
    events: Vec<protocol::Event>,
) {
    let Some((downstream, expected_subscription, lease)) =
        state.pending_methods.remove(&request_id)
    else {
        return;
    };
    if expected_subscription != subscription_id {
        return;
    }
    let Some(selector) = state.downstream_index.get(&downstream) else {
        return;
    };
    let Some(entry) = state.selectors.get_mut(selector).filter(|entry| {
        entry.upstream_id.as_ref() == Some(&subscription_id) && entry.lease.as_ref() == Some(&lease)
    }) else {
        return;
    };
    let EventSubscriptionSelector::WorkerProtocol {
        worker_id,
        internal_session_id: None,
        ..
    } = selector
    else {
        return;
    };
    let Some(sender) = entry.downstreams.get_mut(&downstream) else {
        return;
    };
    for event in events {
        let _ = sender.try_send(BrokerSubscriptionEvent::Event {
            payload: SubscriptionEventPayload::WorkerProtocol {
                worker_id: worker_id.clone(),
                event,
            },
        });
    }
}

fn remove_downstream(state: &mut State, id: u64) {
    state
        .pending_methods
        .retain(|_, (downstream, _, _)| *downstream != id);
    if let Some(selector) = state.downstream_index.remove(&id) {
        if let Some(entry) = state.selectors.get_mut(&selector) {
            entry.downstreams.remove(&id);
            entry.waiting.remove(&id);
        }
    }
}

fn close_all(state: &mut State, replacement: u64) {
    for entry in state.selectors.values_mut() {
        entry.downstreams.extend(entry.waiting.drain());
        broadcast(
            &mut entry.downstreams,
            BrokerSubscriptionEvent::Closed {
                code: SubscriptionTerminationCode::ServerShutdown,
                message: format!(
                    "Runtime registration {} was replaced by {replacement}",
                    state.generation
                ),
            },
        );
    }
}

fn broadcast(downstreams: &mut HashMap<u64, DownstreamSender>, event: BrokerSubscriptionEvent) {
    let mut closed = HashSet::new();
    for (id, sender) in downstreams.iter_mut() {
        if sender.try_send(event.clone()).is_err() {
            closed.insert(*id);
        }
    }
    downstreams.retain(|id, _| !closed.contains(id));
}

async fn send_frame(socket: &mut RuntimeSocket, frame: SubscriptionFrame) -> Result<(), ()> {
    frame.validate().map_err(|_| ())?;
    tokio::time::timeout(
        Duration::from_secs(10),
        socket.send(Message::Text(
            serde_json::to_string(&frame).map_err(|_| ())?.into(),
        )),
    )
    .await
    .map_err(|_| ())?
    .map_err(|_| ())
}

async fn connect_runtime(
    config: &RemoteRuntimeConfig,
    workspace_id: &str,
) -> Result<RuntimeSocket, String> {
    let endpoint = runtime_endpoint(&config.base_url);
    let mut request = endpoint
        .into_client_request()
        .map_err(|error| format!("invalid Runtime subscription endpoint: {error}"))?;
    if let Some(token) = runtime_token(config, workspace_id).await? {
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {token}")
                .parse()
                .map_err(|error| format!("invalid Runtime authorization header: {error}"))?,
        );
    }
    // Retained conversation snapshots use the same frame limits as the direct
    // protocol adapter; the bounded fanout/replay limits apply to live deltas.
    let socket_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_frame_size(None)
        .max_message_size(None);
    if config.strict_public_egress {
        let base_url = config.base_url.clone();
        let (_, addresses) =
            tokio::task::spawn_blocking(move || resolve_strict_remote_runtime_endpoint(&base_url))
                .await
                .map_err(|_| {
                    "Runtime subscription endpoint resolution task failed".to_string()
                })??;
        let stream = tokio::time::timeout(config.timeout, async move {
            let mut last_error = None;
            for address in addresses {
                match tokio::net::TcpStream::connect(address).await {
                    Ok(stream) => return Ok(stream),
                    Err(error) => last_error = Some(error),
                }
            }
            Err(last_error
                .map(|error| error.to_string())
                .unwrap_or_else(|| "no validated Runtime address was available".to_string()))
        })
        .await
        .map_err(|_| "Runtime subscription TCP connection timed out".to_string())??;
        tokio::time::timeout(
            config.timeout,
            client_async_tls_with_config(request, stream, Some(socket_config), None),
        )
        .await
        .map_err(|_| "Runtime subscription TLS/WebSocket handshake timed out".to_string())?
        .map(|(socket, _)| socket)
        .map_err(|error| format!("failed to connect Runtime subscription endpoint: {error}"))
    } else {
        tokio::time::timeout(
            config.timeout,
            connect_async_with_config(request, Some(socket_config), false),
        )
        .await
        .map_err(|_| "Runtime subscription connection timed out".to_string())?
        .map(|(socket, _)| socket)
        .map_err(|error| format!("failed to connect Runtime subscription endpoint: {error}"))
    }
}
fn runtime_endpoint(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}/v1/protocol/ws")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}/v1/protocol/ws")
    } else {
        format!("{base}/v1/protocol/ws")
    }
}
async fn runtime_token(
    config: &RemoteRuntimeConfig,
    _workspace_id: &str,
) -> Result<Option<String>, String> {
    if let Some(authorization) = config.workspace_authorization.as_ref() {
        return authorization
            .issue_async(
                "GET".to_string(),
                "/v1/protocol/ws".to_string(),
                "workers:protocol".to_string(),
                None,
                Vec::new(),
            )
            .await
            .map(Some)
            .map_err(|error| error.message);
    }
    Ok(config.bearer_token.clone())
}
fn update_status(status: &RwLock<RuntimeSubscriptionBrokerStatus>, state: &State, connected: bool) {
    *status.write().expect("broker status poisoned") = RuntimeSubscriptionBrokerStatus {
        connected,
        desired_selectors: state
            .selectors
            .values()
            .filter(|value| !value.downstreams.is_empty())
            .count(),
        upstream_subscriptions: state.upstream_index.len(),
    };
}

#[cfg(test)]
#[path = "runtime_subscription_tests.rs"]
mod tests;

/// Drives the production broker's downstream queue and offline commands
/// deterministically without networking or scheduling a competing consumer.
#[cfg(all(test, unix))]
pub(crate) mod observation_fixture {
    use super::*;

    pub(crate) struct Fixture {
        state: State,
        commands: mpsc::UnboundedReceiver<Command>,
        pub(crate) subscription: BrokerSubscription,
    }

    impl Fixture {
        pub(crate) fn new() -> Self {
            let (sender, commands) = mpsc::unbounded_channel();
            let (events, receiver) = downstream_channel(true);
            let selector = EventSubscriptionSelector::RuntimeWorkers;
            let subscription = BrokerSubscription {
                downstream_id: 1,
                runtime_id: "runtime".into(),
                selector: selector.clone(),
                receiver,
                track_freshness: true,
                commands: sender,
                method_lease: None,
            };
            let mut state = State::new("runtime".into(), 1);
            apply_offline(
                &mut state,
                Command::Subscribe {
                    downstream_id: 1,
                    selector,
                    events,
                },
            );
            Self {
                state,
                commands,
                subscription,
            }
        }

        pub(crate) fn send(&mut self, event: BrokerSubscriptionEvent) {
            let downstreams = &mut self
                .state
                .selectors
                .get_mut(&EventSubscriptionSelector::RuntimeWorkers)
                .unwrap()
                .downstreams;
            broadcast(downstreams, event);
        }

        pub(crate) fn fill_and_disconnect(&mut self, event: BrokerSubscriptionEvent) {
            for _ in 0..DOWNSTREAM_QUEUE_CAPACITY {
                self.send(event.clone());
            }
            self.state
                .disconnected("fixture disconnect with full queue".into());
        }

        pub(crate) fn restart_offline(&mut self) {
            self.subscription.restart().unwrap();
            while let Ok(command) = self.commands.try_recv() {
                apply_offline(&mut self.state, command);
            }
        }
    }
}
