//! Runtime adapter for catalog and connection-bound conversation subscriptions.
use std::sync::Arc;

use protocol::subscription::{
    EventSubscriptionSelector, SubscriptionEventPayload, SubscriptionSnapshot,
};
use worker::ipc::protocol_session::WorkerProtocolProjection;

use crate::error::RuntimeError;
use crate::execution::WorkerProtocolTransport;
use crate::identity::WorkerRef;
use crate::{
    Runtime, RuntimeEventSelectorSubscription, RuntimeSubscriptionRecvError, RuntimeWorkspaceScope,
};

pub struct RuntimeMultiplexedSubscription {
    snapshot: SubscriptionSnapshot,
    source: Source,
}

enum Source {
    Catalog(RuntimeEventSelectorSubscription),
    Protocol {
        runtime: Runtime,
        scope: Option<RuntimeWorkspaceScope>,
        worker: WorkerRef,
        selector: EventSubscriptionSelector,
        /// Initial execution fence, also retained for read-only children.
        captured_transport: Arc<WorkerProtocolTransport>,
        /// Owns the currently paired snapshot/live capture.
        live_transport: Arc<WorkerProtocolTransport>,
        worker_id: protocol::subscription::SubscriptionWorkerId,
        events: tokio::sync::mpsc::Receiver<protocol::Event>,
        projection: WorkerProtocolProjection,
        methods: Option<RuntimeProtocolMethods>,
    },
}

/// Captures one execution, never a lookup of the latest endpoint on delivery.
#[derive(Clone)]
pub struct RuntimeProtocolMethods {
    runtime: Runtime,
    scope: Option<RuntimeWorkspaceScope>,
    worker: WorkerRef,
    transport: Arc<WorkerProtocolTransport>,
}

impl RuntimeProtocolMethods {
    pub async fn send(
        &self,
        method: protocol::Method,
    ) -> Result<Vec<protocol::Event>, RuntimeError> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || match this.scope.as_ref() {
            Some(scope) => this.runtime.send_connected_protocol_method_scoped(
                scope,
                &this.worker,
                &this.transport,
                method,
            ),
            None => {
                this.runtime
                    .send_connected_protocol_method(&this.worker, &this.transport, method)
            }
        })
        .await
        .map_err(|error| {
            RuntimeError::InvalidRequest(format!(
                "protocol dispatch outcome unavailable: {error}; do not retry automatically"
            ))
        })?
    }
}

impl RuntimeMultiplexedSubscription {
    /// Call on the admitted blocking owner: attaching can acquire lifecycle locks.
    pub fn open(
        runtime: Runtime,
        scope: Option<RuntimeWorkspaceScope>,
        selector: EventSubscriptionSelector,
    ) -> Result<Self, RuntimeError> {
        selector
            .validate()
            .map_err(|error| RuntimeError::InvalidRequest(error.to_string()))?;
        let EventSubscriptionSelector::WorkerProtocol {
            worker_id,
            internal_session_id,
            ..
        } = selector.clone()
        else {
            let subscription = match scope.as_ref() {
                Some(scope) => runtime.subscribe_event_selector_scoped(scope, selector),
                None => runtime.subscribe_event_selector(selector),
            }?;
            return Ok(Self {
                snapshot: subscription.snapshot().clone(),
                source: Source::Catalog(subscription),
            });
        };
        let worker = WorkerRef::new(worker_id.as_str().parse().map_err(|error| {
            RuntimeError::InvalidRequest(format!("invalid Worker identity: {error}"))
        })?);
        let mut transport = match scope.as_ref() {
            Some(scope) => runtime.attach_worker_protocol_scoped(scope, &worker),
            None => runtime.attach_worker_protocol(&worker),
        }?;
        let (projection, snapshot) = WorkerProtocolProjection::new(
            transport.snapshot.clone(),
            internal_session_id.as_deref(),
        )
        .map_err(RuntimeError::InvalidRequest)?;
        let events = std::mem::replace(&mut transport.events, tokio::sync::mpsc::channel(1).1);
        let transport = Arc::new(transport);
        let methods = internal_session_id
            .is_none()
            .then(|| RuntimeProtocolMethods {
                runtime: runtime.clone(),
                scope: scope.clone(),
                worker: worker.clone(),
                transport: transport.clone(),
            });
        Ok(Self {
            snapshot: SubscriptionSnapshot::WorkerProtocol {
                worker_id: worker_id.clone(),
                events: vec![snapshot],
            },
            source: Source::Protocol {
                runtime,
                scope,
                worker,
                selector,
                captured_transport: transport.clone(),
                live_transport: transport,
                worker_id,
                events,
                projection,
                methods,
            },
        })
    }

    /// Capture a fresh paired snapshot/live stream on the original execution.
    /// The caller serializes this with recv and method dispatch, publishing the
    /// returned snapshot before reading any event from the replacement stream.
    /// Neither the subscription identity nor its initial method lease changes.
    pub async fn refresh(&mut self) -> Result<SubscriptionSnapshot, RuntimeError> {
        let Source::Protocol {
            runtime,
            scope,
            worker,
            selector,
            captured_transport,
            ..
        } = &self.source
        else {
            return Err(RuntimeError::InvalidRequest(
                "catalog subscriptions do not support conversation refresh".to_string(),
            ));
        };
        let runtime = runtime.clone();
        let scope = scope.clone();
        let worker = worker.clone();
        let selector = selector.clone();
        let captured_transport = captured_transport.clone();
        let fresh = tokio::task::spawn_blocking(move || {
            let validate = || {
                captured_transport.validate().map_err(|result| {
                    RuntimeError::WorkerExecutionRejected {
                        worker_id: worker.worker_id,
                        operation: result.operation,
                        outcome: result.outcome,
                        message: result.message_or_default(),
                        result,
                    }
                })
            };
            validate()?;
            let fresh = Self::open(runtime, scope, selector)?;
            // Attaching may have raced execution replacement. Never install a
            // stream captured from the replacement, even for read-only children.
            validate()?;
            Ok::<_, RuntimeError>(fresh)
        })
        .await
        .map_err(|error| {
            RuntimeError::InvalidRequest(format!("subscription refresh unavailable: {error}"))
        })??;

        if let (
            Source::Protocol {
                live_transport,
                events,
                projection,
                ..
            },
            Source::Protocol {
                live_transport: fresh_transport,
                events: fresh_events,
                projection: fresh_projection,
                ..
            },
        ) = (&mut self.source, fresh.source)
        {
            *live_transport = fresh_transport;
            *events = fresh_events;
            *projection = fresh_projection;
        }
        self.snapshot = fresh.snapshot;
        Ok(self.snapshot.clone())
    }

    pub fn snapshot(&self) -> &SubscriptionSnapshot {
        &self.snapshot
    }

    pub fn methods(&self) -> Option<RuntimeProtocolMethods> {
        match &self.source {
            Source::Protocol { methods, .. } => methods.clone(),
            Source::Catalog(_) => None,
        }
    }

    pub async fn recv(&mut self) -> Result<SubscriptionEventPayload, RuntimeSubscriptionRecvError> {
        match &mut self.source {
            Source::Catalog(subscription) => subscription.recv().await.map(|update| update.payload),
            Source::Protocol {
                worker_id,
                events,
                projection,
                ..
            } => {
                if projection.is_terminal() {
                    return Err(RuntimeSubscriptionRecvError::Closed);
                }
                while let Some(event) = events.recv().await {
                    if let Some(event) = projection.project_event(event) {
                        return Ok(SubscriptionEventPayload::WorkerProtocol {
                            worker_id: worker_id.clone(),
                            event,
                        });
                    }
                }
                Err(RuntimeSubscriptionRecvError::Closed)
            }
        }
    }
}
