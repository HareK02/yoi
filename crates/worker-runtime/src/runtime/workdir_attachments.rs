use super::*;
use runtime_api::{
    WorkerWorkdirAttachmentsOperationObservation as OperationObservation,
    WorkerWorkdirAttachmentsOperationOutcome as Outcome,
    WorkerWorkdirAttachmentsOperationReceipt as Receipt,
    WorkerWorkdirAttachmentsOperationRequest as Request,
};

/// Attachment authority has its own incarnation fence, independent of execution
/// state and Restore observations. Owners survive supersession for this aggregate's
/// lifetime; the canonical aggregate size limit provides replay-history backpressure.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkdirAttachmentsGuard {
    pub(super) generation: String,
    owners: BTreeMap<String, WorkdirAttachmentsOwner>,
    /// Durable unresolved admission. A new Controller must never reconstruct it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_route: Option<runtime_api::WorkerWorkdirRouteReservationRequest>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    rejected_routes: BTreeMap<String, runtime_api::WorkerWorkdirRouteReservationRequest>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkdirAttachmentsOwner {
    workspace_id: Option<String>,
    receipt: Receipt,
    #[serde(default)]
    source_bound: bool,
    #[serde(default)]
    settled: bool,
}

impl Default for WorkdirAttachmentsGuard {
    fn default() -> Self {
        Self {
            generation: Uuid::now_v7().to_string(),
            owners: BTreeMap::new(),
            pending_route: None,
            rejected_routes: BTreeMap::new(),
        }
    }
}

impl WorkdirAttachmentsGuard {
    pub(super) fn has_pending_route(&self) -> bool {
        self.pending_route.is_some()
    }

    pub(super) fn rotate(&mut self) {
        self.generation = Uuid::now_v7().to_string();
    }

    pub(crate) fn validate(
        &self,
        worker_ref: &WorkerRef,
        workspace_id: &Option<String>,
    ) -> Result<(), RuntimeError> {
        if self.generation.trim().is_empty() {
            return Err(RuntimeError::InvalidRequest(
                "missing attachment generation".into(),
            ));
        }
        if let Some(pending) = &self.pending_route {
            validate_request(&pending.request)?;
            if pending.expected_runtime_owner.trim().is_empty() {
                return Err(RuntimeError::InvalidRequest(
                    "missing pending route owner".into(),
                ));
            }
        }
        for (id, owner) in &self.owners {
            validate_request(&owner.receipt.request)?;
            if id != &owner.receipt.request.request_id
                || owner.workspace_id != *workspace_id
                || owner.receipt.worker_ref.worker_id != worker_ref.worker_id
                || owner.receipt.resulting_generation.trim().is_empty()
                || owner.receipt.resulting_generation == owner.receipt.request.expected_generation
            {
                return Err(RuntimeError::InvalidRequest(
                    "invalid attachment operation owner".into(),
                ));
            }
        }
        Ok(())
    }

    // Reads must not change the receipt-only preconditions of apply/settle.
    fn observation(
        &self,
        worker_ref: &WorkerRef,
        workspace_id: &Option<String>,
        request: &Request,
    ) -> Outcome {
        let id = &request.request_id;
        let pending = self
            .pending_route
            .as_ref()
            .filter(|r| &r.request.request_id == id);
        if let Some(rejected) = self.rejected_routes.get(id) {
            return if rejected.request != *request {
                Outcome::Conflict
            } else if self.owners.contains_key(id) || pending.is_some() {
                Outcome::Unconfirmed
            } else {
                Outcome::ReservationRejected
            };
        }
        let outcome = self.outcome(worker_ref, workspace_id, request);
        if let Some(pending) = pending {
            if pending.request != *request {
                return Outcome::Conflict;
            }
            if matches!(outcome, Outcome::Absent) {
                return Outcome::ReservationPending;
            }
        }
        match outcome {
            Outcome::Receipt { receipt }
                if self.owners[id].source_bound && self.owners[id].settled =>
            {
                Outcome::Settled { receipt }
            }
            other => other,
        }
    }

    fn outcome(
        &self,
        worker_ref: &WorkerRef,
        workspace_id: &Option<String>,
        request: &Request,
    ) -> Outcome {
        match self.owners.get(&request.request_id) {
            None => Outcome::Absent,
            Some(owner)
                if owner.workspace_id == *workspace_id
                    && owner.receipt.worker_ref.worker_id == worker_ref.worker_id
                    && owner.receipt.request == *request =>
            {
                Outcome::Receipt {
                    receipt: owner.receipt.clone(),
                }
            }
            Some(_) => Outcome::Conflict,
        }
    }
}

fn validate_request_identity(request: &Request) -> Result<(), RuntimeError> {
    if request.request_id.trim().is_empty() || request.expected_generation.trim().is_empty() {
        return Err(RuntimeError::InvalidRequest(
            "attachment operation requires requestId and expectedGeneration".into(),
        ));
    }
    Ok(())
}

fn validate_request(request: &Request) -> Result<Vec<LogicalWorkdirAttachment>, RuntimeError> {
    validate_request_identity(request)?;
    let attachments = request
        .logical_workdir_attachments
        .iter()
        .map(|attachment| LogicalWorkdirAttachment {
            alias: attachment.alias.clone(),
            working_directory_id: attachment.working_directory_id.clone(),
            capabilities: attachment.capabilities,
        })
        .collect::<Vec<_>>();
    validate_logical_workdir_attachments(&attachments)?;
    Ok(attachments)
}

impl RuntimeState {
    // In particular, a query must not adopt an unclaimed Workspace owner.
    pub(super) fn check_attachment_scope(
        &mut self,
        worker_ref: &WorkerRef,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<(), RuntimeError> {
        if let Some(scope) = scope {
            self.check_worker_read_scope(worker_ref, scope)?;
        }
        Ok(())
    }
}

impl Runtime {
    pub fn observe_worker_workdir_route_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        alias: &workdir::WorkdirAttachmentAlias,
    ) -> Result<runtime_api::WorkerWorkdirRouteObservation, RuntimeError> {
        let mut state = self.lock()?;
        state.check_attachment_scope(worker_ref, Some(scope))?;
        let backend = state.execution_backend.clone().ok_or_else(|| {
            RuntimeError::ExecutionBackendUnavailable {
                message: "live Controller backend unavailable".into(),
            }
        })?;
        drop(state);
        backend
            .observe_workdir_route(worker_ref, alias)
            .map_err(|message| RuntimeError::ExecutionBackendUnavailable { message })
    }

    /// Persist admission before asking the live Controller to exclude use. The
    /// saved source owner is never refreshed after restart or response loss.
    pub fn reserve_source_bound_workdir_change_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        reservation: runtime_api::WorkerWorkdirRouteReservationRequest,
    ) -> Result<runtime_api::WorkerWorkdirRouteReserved, RuntimeError> {
        use runtime_api::WorkerWorkdirRouteReservationOutcome as Admission;
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _held = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        let mut state = self.lock()?;
        state.check_attachment_scope(worker_ref, Some(scope))?;
        state.refresh_uncertain_worker_write(worker_ref)?;
        state.check_attachment_scope(worker_ref, Some(scope))?;
        state.ensure_running()?;
        let attachments = validate_request(&reservation.request)?;
        if reservation.expected_runtime_owner.trim().is_empty() {
            return Err(RuntimeError::InvalidRequest(
                "route owner is required".into(),
            ));
        }
        let conflict = || RuntimeError::WorkdirAttachmentsRequestConflict {
            worker_id: worker_ref.worker_id,
        };
        let mut candidate = state.worker(worker_ref)?.clone();
        let guard = &candidate.workdir_attachments_guard;
        if let Some(rejected) = guard.rejected_routes.get(&reservation.request.request_id) {
            if rejected != &reservation {
                return Err(conflict());
            }
            return Ok(runtime_api::WorkerWorkdirRouteReserved {
                worker_ref: runtime_api::WorkerRef {
                    worker_id: worker_ref.worker_id,
                },
                reservation,
                outcome: Admission::Rejected,
            });
        }
        if guard.owners.contains_key(&reservation.request.request_id) {
            return Err(conflict());
        }
        if let Some(saved) = &guard.pending_route {
            if saved != &reservation {
                return Err(conflict());
            }
        } else {
            if candidate.has_pending_lifecycle_operation() {
                return Err(conflict());
            }
            if guard.generation != reservation.request.expected_generation {
                return Err(RuntimeError::WorkdirAttachmentsGenerationStale {
                    worker_id: worker_ref.worker_id,
                });
            }
            let without_alias = |set: &[LogicalWorkdirAttachment]| {
                set.iter()
                    .filter(|item| item.alias != reservation.alias)
                    .map(|item| {
                        (
                            item.alias.clone(),
                            (item.working_directory_id.clone(), item.capabilities),
                        )
                    })
                    .collect::<BTreeMap<_, _>>()
            };
            if without_alias(&candidate.logical_workdir_attachments) != without_alias(&attachments)
            {
                return Err(RuntimeError::InvalidRequest(
                    "a live route reservation changes exactly one alias".into(),
                ));
            }
            for item in &attachments {
                state.ensure_workdir_not_removing(&item.working_directory_id)?;
            }
            candidate
                .clone()
                .apply_logical_workdir_attachments_with_route_admission(attachments, true)?;
            candidate.workdir_attachments_guard.pending_route = Some(reservation.clone());
            state.persist_worker_record_with_fence(&candidate)?;
            state.workers.insert(worker_ref.worker_id, candidate);
        }
        let backend = state.execution_backend.clone().ok_or_else(|| {
            RuntimeError::ExecutionBackendUnavailable {
                message: "live Controller backend unavailable".into(),
            }
        })?;
        drop(state);
        let outcome = backend
            .reserve_source_bound_workdir_change(worker_ref, &reservation)
            .map_err(|message| RuntimeError::ExecutionBackendUnavailable { message })?;
        if outcome == Admission::Rejected {
            // Only the typed, completed pre-apply refusal can release admission.
            // A timeout/provider error retains pending_route, including on restart.
            let mut state = self.lock()?;
            state.check_attachment_scope(worker_ref, Some(scope))?;
            let mut candidate = state.worker(worker_ref)?.clone();
            if candidate.workdir_attachments_guard.pending_route.as_ref() != Some(&reservation) {
                return Err(conflict());
            }
            candidate.workdir_attachments_guard.pending_route = None;
            candidate
                .workdir_attachments_guard
                .rejected_routes
                .insert(reservation.request.request_id.clone(), reservation.clone());
            state.persist_worker_record_with_fence(&candidate)?;
            state.workers.insert(worker_ref.worker_id, candidate);
        }
        Ok(runtime_api::WorkerWorkdirRouteReserved {
            worker_ref: runtime_api::WorkerRef {
                worker_id: worker_ref.worker_id,
            },
            reservation,
            outcome,
        })
    }

    pub fn worker_workdir_route_generation_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        alias: &workdir::WorkdirAttachmentAlias,
    ) -> Result<Option<u64>, RuntimeError> {
        let mut state = self.lock()?;
        state.check_attachment_scope(worker_ref, Some(scope))?;
        let backend = state.execution_backend.clone().ok_or_else(|| {
            RuntimeError::ExecutionBackendUnavailable {
                message: "live Controller backend unavailable".into(),
            }
        })?;
        drop(state);
        backend
            .workdir_route_generation(worker_ref, alias)
            .map_err(|message| RuntimeError::ExecutionBackendUnavailable { message })
    }

    /// In-process Host seam only. The Host must retain its canonical link writer
    /// lock, authorize the supplied session (including scope/cwd/provider limits),
    /// and keep that same source handle for exact retries. Remote Hosts have no
    /// equivalent RPC until their authenticated session-opening adapter is wired.
    pub fn reserve_worker_workdir_change_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        change: crate::execution::WorkerWorkdirRouteChange,
    ) -> Result<(), RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        let mut state = self.lock()?;
        state.check_attachment_scope(worker_ref, Some(scope))?;
        state.refresh_uncertain_worker_write(worker_ref)?;
        state.check_attachment_scope(worker_ref, Some(scope))?;
        state.ensure_running()?;
        let attachments = validate_request(&change.request)?;
        for attachment in &attachments {
            state.ensure_workdir_not_removing(&attachment.working_directory_id)?;
        }
        let worker = state.worker(worker_ref)?;
        if !matches!(
            worker.workdir_attachments_guard.outcome(
                worker_ref,
                &worker.workspace_id,
                &change.request
            ),
            Outcome::Absent
        ) {
            return Err(RuntimeError::WorkdirAttachmentsRequestConflict {
                worker_id: worker_ref.worker_id,
            });
        }
        if worker.workdir_attachments_guard.generation != change.request.expected_generation {
            return Err(RuntimeError::WorkdirAttachmentsGenerationStale {
                worker_id: worker_ref.worker_id,
            });
        }
        if worker.has_pending_lifecycle_operation() {
            return Err(RuntimeError::WorkdirAttachmentsRequestConflict {
                worker_id: worker_ref.worker_id,
            });
        }
        let without_alias = |set: &[LogicalWorkdirAttachment]| {
            set.iter()
                .filter(|item| item.alias != change.alias)
                .map(|item| {
                    (
                        item.alias.clone(),
                        (item.working_directory_id.clone(), item.capabilities),
                    )
                })
                .collect::<BTreeMap<_, _>>()
        };
        if without_alias(&worker.logical_workdir_attachments) != without_alias(&attachments) {
            return Err(RuntimeError::InvalidRequest(
                "a live route reservation changes exactly one alias".into(),
            ));
        }
        let desired = attachments.iter().find(|item| item.alias == change.alias);
        match (desired, &change.source) {
            (None, None) => {}
            (Some(desired), Some((source, _)))
                if source.workdir().id().as_str() == desired.working_directory_id
                    && source.capabilities() == desired.capabilities => {}
            _ => {
                return Err(RuntimeError::InvalidRequest(
                    "authorized live source does not match the desired attachment".into(),
                ));
            }
        }
        worker
            .clone()
            .apply_logical_workdir_attachments_with_route_admission(attachments, true)?;
        let backend = state.execution_backend.clone().ok_or_else(|| {
            RuntimeError::ExecutionBackendUnavailable {
                message: "live Workdir reservation requires a Controller backend".into(),
            }
        })?;
        drop(state);
        backend
            .reserve_workdir_change(worker_ref, &change)
            .map_err(|message| RuntimeError::ExecutionBackendUnavailable { message })
    }

    /// Apply only a previously reserved live change. Route publication precedes
    /// the canonical receipt but stays fenced through an uncertain save and the
    /// Host's subsequent canonical link commit. Exact retry never replaces the
    /// admitted source or drops the fence.
    pub fn apply_reserved_worker_workdir_change_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        request: Request,
    ) -> Result<Receipt, RuntimeError> {
        self.apply_worker_workdir_attachments_operation_with_scope(
            worker_ref,
            request,
            Some(scope),
            true,
        )
    }

    /// Call after canonical link commit for success, or after an exact known
    /// pre-effect rejection. Absent receipt alone does not authorize releasing
    /// an already-published route. Unconfirmed observations retain the fence.
    pub fn settle_worker_workdir_change_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        request: Request,
    ) -> Result<(), RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _held = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        validate_request_identity(&request)?;
        let mut state = self.lock()?;
        state.check_attachment_scope(worker_ref, Some(scope))?;
        state.refresh_uncertain_worker_write(worker_ref)?;
        state.check_attachment_scope(worker_ref, Some(scope))?;
        let worker = state.worker(worker_ref)?;
        let applied = match worker.workdir_attachments_guard.outcome(
            worker_ref,
            &worker.workspace_id,
            &request,
        ) {
            Outcome::Receipt { receipt } if receipt.request == request => true,
            Outcome::Absent
                if worker.workdir_attachments_guard.generation == request.expected_generation =>
            {
                false
            }
            _ => {
                return Err(RuntimeError::ExecutionBackendUnavailable {
                    message:
                        "exact Workdir change outcome is unconfirmed; reservation remains held"
                            .into(),
                });
            }
        };
        if let Some(owner) = worker
            .workdir_attachments_guard
            .owners
            .get(&request.request_id)
        {
            if owner.receipt.request == request && owner.settled {
                return Ok(());
            }
        }
        let pending = worker.workdir_attachments_guard.pending_route.clone();
        if pending
            .as_ref()
            .is_some_and(|pending| pending.request != request)
        {
            return Err(RuntimeError::WorkdirAttachmentsRequestConflict {
                worker_id: worker_ref.worker_id,
            });
        }
        let backend = state.execution_backend.clone().ok_or_else(|| {
            RuntimeError::ExecutionBackendUnavailable {
                message: "reserved Controller backend unavailable".into(),
            }
        })?;
        drop(state);
        backend
            .settle_reserved_workdir_change(worker_ref, &request, applied)
            .map_err(|message| RuntimeError::ExecutionBackendUnavailable { message })?;
        // Persist acknowledgement for response-loss replay after restart without
        // reconstructing an old source or publishing a route.
        let mut state = self.lock()?;
        state.check_attachment_scope(worker_ref, Some(scope))?;
        let mut candidate = state.worker(worker_ref)?.clone();
        if candidate.workdir_attachments_guard.pending_route != pending {
            return Err(RuntimeError::WorkdirAttachmentsRequestConflict {
                worker_id: worker_ref.worker_id,
            });
        }
        candidate.workdir_attachments_guard.pending_route = None;
        if let Some(owner) = candidate
            .workdir_attachments_guard
            .owners
            .get_mut(&request.request_id)
        {
            if owner.receipt.request != request {
                return Err(RuntimeError::WorkdirAttachmentsRequestConflict {
                    worker_id: worker_ref.worker_id,
                });
            }
            owner.settled = true;
        }
        state.persist_worker_record_with_fence(&candidate)?;
        state.workers.insert(worker_ref.worker_id, candidate);
        Ok(())
    }

    pub fn apply_worker_workdir_attachments_operation(
        &self,
        worker_ref: &WorkerRef,
        request: Request,
    ) -> Result<Receipt, RuntimeError> {
        self.apply_worker_workdir_attachments_operation_with_scope(worker_ref, request, None, false)
    }

    pub fn apply_worker_workdir_attachments_operation_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        request: Request,
    ) -> Result<Receipt, RuntimeError> {
        self.apply_worker_workdir_attachments_operation_with_scope(
            worker_ref,
            request,
            Some(scope),
            false,
        )
    }

    fn apply_worker_workdir_attachments_operation_with_scope(
        &self,
        worker_ref: &WorkerRef,
        request: Request,
        scope: Option<&RuntimeWorkspaceScope>,
        reserved_live_change: bool,
    ) -> Result<Receipt, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        validate_request_identity(&request)?;
        let mut state = self.lock()?;
        state.check_attachment_scope(worker_ref, scope)?;
        state.refresh_uncertain_worker_write(worker_ref)?;
        state.check_attachment_scope(worker_ref, scope)?;
        let worker = state.worker(worker_ref)?;
        if worker
            .workdir_attachments_guard
            .rejected_routes
            .contains_key(&request.request_id)
            || worker
                .workdir_attachments_guard
                .pending_route
                .as_ref()
                .is_some_and(|pending| !reserved_live_change || pending.request != request)
        {
            return Err(RuntimeError::WorkdirAttachmentsRequestConflict {
                worker_id: worker_ref.worker_id,
            });
        }
        match worker
            .workdir_attachments_guard
            .outcome(worker_ref, &worker.workspace_id, &request)
        {
            Outcome::Receipt { receipt } => {
                if reserved_live_change {
                    let backend = state.execution_backend.clone().ok_or_else(|| {
                        RuntimeError::ExecutionBackendUnavailable {
                            message: "reserved live apply evidence requires its Controller".into(),
                        }
                    })?;
                    drop(state);
                    // A receipt created by the older projection-only path is
                    // not proof that this Controller applied a reserved route.
                    backend
                        .apply_reserved_workdir_change(worker_ref, &request)
                        .map_err(|message| RuntimeError::ExecutionBackendUnavailable { message })?;
                }
                return Ok(receipt);
            }
            Outcome::Conflict => {
                return Err(RuntimeError::WorkdirAttachmentsRequestConflict {
                    worker_id: worker_ref.worker_id,
                });
            }
            _ => {}
        }
        if worker.workdir_attachments_guard.generation != request.expected_generation {
            return Err(RuntimeError::WorkdirAttachmentsGenerationStale {
                worker_id: worker_ref.worker_id,
            });
        }
        if worker.has_pending_lifecycle_operation() {
            return Err(RuntimeError::WorkdirAttachmentsRequestConflict {
                worker_id: worker_ref.worker_id,
            });
        }
        state.ensure_running()?;
        let attachments = validate_request(&request)?;
        for attachment in &attachments {
            state.ensure_workdir_not_removing(&attachment.working_directory_id)?;
        }
        // Validate ownership, restore claims and local alias conflicts before
        // any live effect. Refresh the candidate after notification delivery so
        // concurrent execution observations are not overwritten by this clone.
        state
            .worker(worker_ref)?
            .clone()
            .apply_logical_workdir_attachments_with_route_admission(
                attachments.clone(),
                reserved_live_change,
            )?;
        let backend = state.execution_backend.clone();
        drop(state);
        // Provider release alone does not remove the Controller's proxy routes.
        // Do this before the receipt: a failed notice or live cleanup remains
        // retryable under this exact request, never a successful projection-only
        // operation. Keep the Worker operation lock, but not the Runtime lock.
        if reserved_live_change {
            backend
                .as_ref()
                .ok_or_else(|| RuntimeError::ExecutionBackendUnavailable {
                    message: "reserved live Workdir change requires a Controller backend".into(),
                })?
                .apply_reserved_workdir_change(worker_ref, &request)
                .map_err(|message| RuntimeError::ExecutionBackendUnavailable { message })?;
        } else if let Some(backend) = backend {
            let desired = attachments
                .iter()
                .map(|attachment| {
                    (
                        attachment.alias.clone(),
                        attachment.working_directory_id.clone(),
                    )
                })
                .collect::<Vec<_>>();
            backend
                .revoke_workdir_attachments(worker_ref, &request.request_id, &desired)
                .map_err(|message| RuntimeError::ExecutionBackendUnavailable { message })?;
        }
        let mut state = self.lock()?;
        let mut candidate = state.worker(worker_ref)?.clone();
        candidate.apply_logical_workdir_attachments_with_route_admission(
            attachments,
            reserved_live_change,
        )?;
        let source_bound = candidate
            .workdir_attachments_guard
            .pending_route
            .as_ref()
            .is_some_and(|pending| pending.request == request);
        let receipt = Receipt {
            worker_ref: runtime_api::WorkerRef {
                worker_id: worker_ref.worker_id,
            },
            request,
            resulting_generation: candidate.workdir_attachments_guard.generation.clone(),
        };
        candidate.workdir_attachments_guard.owners.insert(
            receipt.request.request_id.clone(),
            WorkdirAttachmentsOwner {
                workspace_id: candidate.workspace_id.clone(),
                receipt: receipt.clone(),
                source_bound,
                settled: false,
            },
        );
        // One canonical save contains the owner, receipt, desired set, generation,
        // and pruned local/Restore claims. No receipt is synthesized by set equality.
        state.persist_worker_record_with_fence(&candidate)?;
        state.workers.insert(worker_ref.worker_id, candidate);
        state.publish_worker_upsert(worker_ref.worker_id)?;
        Ok(receipt)
    }

    pub fn observe_worker_workdir_attachments_operation(
        &self,
        worker_ref: &WorkerRef,
        request: Request,
    ) -> Result<OperationObservation, RuntimeError> {
        self.observe_worker_workdir_attachments_operation_with_scope(worker_ref, request, None)
    }

    pub fn observe_worker_workdir_attachments_operation_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        request: Request,
    ) -> Result<OperationObservation, RuntimeError> {
        self.observe_worker_workdir_attachments_operation_with_scope(
            worker_ref,
            request,
            Some(scope),
        )
    }

    fn observe_worker_workdir_attachments_operation_with_scope(
        &self,
        worker_ref: &WorkerRef,
        request: Request,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<OperationObservation, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        validate_request_identity(&request)?;
        let mut state = self.lock()?;
        state.check_attachment_scope(worker_ref, scope)?;
        let worker = state.worker(worker_ref)?;
        let mut result = worker.workdir_attachments_guard.observation(
            worker_ref,
            &worker.workspace_id,
            &request,
        );
        let mut current_generation = Some(worker.workdir_attachments_guard.generation.clone());
        #[cfg(feature = "fs-store")]
        if let Some(store) = state.fs_store() {
            // Read/sync only. Never refresh/adopt canonical memory, reserve an
            // owner, resend a request, or compensate a superseded operation.
            let (observed, consistent) =
                store.reconcile_worker_record(&worker.persisted_record())?;
            if observed.workspace_id != worker.workspace_id {
                result = Outcome::Unconfirmed;
                current_generation = None;
            } else {
                result = observed.workdir_attachments_guard.observation(
                    worker_ref,
                    &observed.workspace_id,
                    &request,
                );
                if !consistent {
                    current_generation = None;
                }
            }
        }
        Ok(OperationObservation {
            worker_ref: runtime_api::WorkerRef {
                worker_id: worker_ref.worker_id,
            },
            request,
            result,
            current_generation,
        })
    }

    pub fn observe_worker_workdir_attachments_state(
        &self,
        worker_ref: &WorkerRef,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> Result<runtime_api::WorkerWorkdirAttachmentsObservation, RuntimeError> {
        self.observe_worker_workdir_attachments_with_scope(worker_ref, attachments, None)
    }

    pub fn observe_worker_workdir_attachments_state_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> Result<runtime_api::WorkerWorkdirAttachmentsObservation, RuntimeError> {
        self.observe_worker_workdir_attachments_with_scope(worker_ref, attachments, Some(scope))
    }
}
