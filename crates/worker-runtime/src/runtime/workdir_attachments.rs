use super::*;
use runtime_api::{
    WorkerWorkdirAttachmentsOperationObservation as OperationObservation,
    WorkerWorkdirAttachmentsOperationOutcome as Outcome,
    WorkerWorkdirAttachmentsOperationReceipt as Receipt,
    WorkerWorkdirAttachmentsOperationRequest as Request,
    WorkerWorkdirRouteSettlementDisposition as Disposition,
    WorkerWorkdirRouteSettlementRequest as Settlement,
};

/// Attachment authority has its own incarnation fence, independent of execution
/// state and Restore observations. Projection-only operations retain their
/// existing receipt semantics; managed live changes retain only the current fence.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkdirAttachmentsGuard {
    pub(super) generation: String,
    owners: BTreeMap<String, WorkdirAttachmentsOwner>,
    /// Current exclusion, saved only after the Router admits a new lease. The
    /// older format also used this field before dispatch: a legacy pending
    /// entry is ambiguous and must not reconstruct its source or release a lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_route: Option<runtime_api::WorkerWorkdirRouteReservationRequest>,
    /// Exact canonical apply evidence for this fence only, not a replay history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route_apply: Option<Receipt>,
    // Accept old aggregates without treating their refusal journal as evidence
    // or authority. Do not serialize it on the next ordinary aggregate write.
    #[serde(default, rename = "rejected_routes", skip_serializing)]
    _legacy_rejected_routes: BTreeMap<String, runtime_api::WorkerWorkdirRouteReservationRequest>,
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
            route_apply: None,
            _legacy_rejected_routes: BTreeMap::new(),
        }
    }
}

impl WorkdirAttachmentsGuard {
    pub(super) fn has_pending_route(&self) -> bool {
        self.pending_route.is_some()
    }

    pub(super) fn reserves_workdir(&self, id: &str) -> bool {
        self.pending_route.as_ref().is_some_and(|reservation| {
            reservation
                .request
                .logical_workdir_attachments
                .iter()
                .any(|item| item.alias == reservation.alias && item.working_directory_id == id)
        })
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
        if let Some(receipt) = &self.route_apply
            && (self.pending_route.as_ref().map(|pending| &pending.request)
                != Some(&receipt.request)
                || receipt.worker_ref.worker_id != worker_ref.worker_id
                || receipt.resulting_generation.trim().is_empty()
                || receipt.resulting_generation == receipt.request.expected_generation
                || self.owners.contains_key(&receipt.request.request_id))
        {
            return Err(RuntimeError::InvalidRequest(
                "invalid current Workdir apply evidence".into(),
            ));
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

    pub(super) fn managed_routes_confirmed(
        &self,
        worker_ref: &WorkerRef,
        backend: Option<crate::execution::WorkerExecutionBackendRef>,
        canonical: &[LogicalWorkdirAttachment],
    ) -> bool {
        let pending = match (&self.pending_route, &self.route_apply) {
            (None, None) => None,
            (Some(pending), None) if pending.request.expected_generation == self.generation => {
                Some((pending, false))
            }
            (Some(pending), Some(receipt))
                if receipt.request == pending.request
                    && receipt.worker_ref.worker_id == worker_ref.worker_id
                    && receipt.resulting_generation == self.generation
                    && validate_request(&receipt.request).is_ok_and(|mut set| {
                        set.sort_by(|left, right| left.alias.cmp(&right.alias));
                        set.as_slice() == canonical
                    }) =>
            {
                Some((pending, true))
            }
            _ => return false,
        };
        backend.is_some_and(|backend| {
            backend.managed_workdir_routes_match(worker_ref, canonical, pending) == Ok(true)
        })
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
                if self
                    .owners
                    .get(id)
                    .is_some_and(|owner| owner.source_bound && owner.settled) =>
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
        if let Some(receipt) = &self.route_apply
            && receipt.request.request_id == request.request_id
        {
            return if receipt.worker_ref.worker_id == worker_ref.worker_id
                && receipt.request == *request
            {
                Outcome::Receipt {
                    receipt: receipt.clone(),
                }
            } else {
                Outcome::Conflict
            };
        }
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

fn verify_route_owner(
    backend: &WorkerExecutionBackendRef,
    worker_ref: &WorkerRef,
    reservation: &runtime_api::WorkerWorkdirRouteReservationRequest,
) -> Result<(), RuntimeError> {
    let observed = backend
        .observe_workdir_route(worker_ref, &reservation.alias)
        .map_err(|message| RuntimeError::ExecutionBackendUnavailable { message })?;
    if observed.runtime_owner != reservation.expected_runtime_owner {
        return Err(RuntimeError::ExecutionBackendUnavailable {
            message: "reserved Controller owner is no longer current".into(),
        });
    }
    Ok(())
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

    /// Ask the Router to exclude live use first. Only real admission can leave
    /// a durable current fence; refusals and pre-admission failures leave no record.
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
        // Cleanup must not admit while the Controller is opening the source.
        // After admission the live route fence protects the destination instead.
        let _workdir_use = WorkdirOperationGuard::reserve(
            &self.inner,
            reservation
                .request
                .logical_workdir_attachments
                .iter()
                .filter(|item| item.alias == reservation.alias)
                .map(|item| item.working_directory_id.as_str()),
        )?;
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
        let candidate = state.worker(worker_ref)?;
        let guard = &candidate.workdir_attachments_guard;
        #[cfg(feature = "fs-store")]
        state.ensure_worker_removal_not_frozen(worker_ref.worker_id)?;
        if guard.owners.contains_key(&reservation.request.request_id) {
            return Err(conflict());
        }
        let backend = state.execution_backend.clone().ok_or_else(|| {
            RuntimeError::ExecutionBackendUnavailable {
                message: "live Controller backend unavailable".into(),
            }
        })?;
        let already_fenced = guard.pending_route.is_some();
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
        }
        drop(state);
        let outcome = backend
            .reserve_source_bound_workdir_change(worker_ref, &reservation, already_fenced)
            .map_err(|message| RuntimeError::ExecutionBackendUnavailable { message })?;
        if outcome == Admission::Reserved && !already_fenced {
            let mut state = self.lock()?;
            state.check_attachment_scope(worker_ref, Some(scope))?;
            let mut candidate = state.worker(worker_ref)?.clone();
            if candidate.workdir_attachments_guard.has_pending_route()
                || candidate.workdir_attachments_guard.generation
                    != reservation.request.expected_generation
            {
                return Err(conflict());
            }
            candidate.workdir_attachments_guard.pending_route = Some(reservation.clone());
            let saved = state.persist_worker_record_with_fence(&candidate);
            // This is already a real lease, even if saving its marker failed.
            // Keep the exact in-process fence for apply, Stop and removal;
            // observation still rereads both the durable state and the Router.
            state.workers.insert(worker_ref.worker_id, candidate);
            saved?;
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
        #[cfg(feature = "fs-store")]
        state.ensure_worker_removal_not_frozen(worker_ref.worker_id)?;
        if worker.workdir_attachments_guard.has_pending_route()
            || !matches!(
                worker.workdir_attachments_guard.outcome(
                    worker_ref,
                    &worker.workspace_id,
                    &change.request
                ),
                Outcome::Absent
            )
        {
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
        settlement: Settlement,
    ) -> Result<(), RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _held = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        let Settlement {
            request,
            disposition,
        } = settlement;
        validate_request_identity(&request)?;
        let mut state = self.lock()?;
        state.check_attachment_scope(worker_ref, Some(scope))?;
        state.refresh_uncertain_worker_write(worker_ref)?;
        state.check_attachment_scope(worker_ref, Some(scope))?;
        let worker = state.worker(worker_ref)?;
        let guard = &worker.workdir_attachments_guard;
        let applied = match (
            disposition,
            guard.outcome(worker_ref, &worker.workspace_id, &request),
        ) {
            (Disposition::Unapplied, Outcome::Absent)
                if guard.generation == request.expected_generation =>
            {
                false
            }
            (
                Disposition::Applied {
                    resulting_generation,
                },
                Outcome::Receipt { receipt },
            ) if receipt.request == request
                && receipt.resulting_generation == resulting_generation
                && guard.generation == resulting_generation =>
            {
                true
            }
            _ => {
                return Err(RuntimeError::WorkdirAttachmentsRequestConflict {
                    worker_id: worker_ref.worker_id,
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
        if let Some(pending) = &pending {
            verify_route_owner(&backend, worker_ref, pending)?;
        }
        // The Router checks this disposition atomically with the live apply bit.
        // In particular, an apply that failed to save cannot be cancelled here.
        backend
            .settle_reserved_workdir_change(worker_ref, &request, applied)
            .map_err(|message| RuntimeError::ExecutionBackendUnavailable { message })?;
        if pending.is_none() && !applied {
            // An exact Router admission can exist even if saving its fence failed.
            // A successful unapplied release in that case has nothing to persist.
            return Ok(());
        }
        // Retire the current fence and its apply evidence, without accumulating
        // new durable settlement history. Older owners keep their existing semantics.
        let mut state = self.lock()?;
        state.check_attachment_scope(worker_ref, Some(scope))?;
        let mut candidate = state.worker(worker_ref)?.clone();
        if candidate.workdir_attachments_guard.pending_route != pending {
            return Err(RuntimeError::WorkdirAttachmentsRequestConflict {
                worker_id: worker_ref.worker_id,
            });
        }
        candidate.workdir_attachments_guard.pending_route = None;
        candidate.workdir_attachments_guard.route_apply = None;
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
        let pending = worker.workdir_attachments_guard.pending_route.clone();
        if pending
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
                    // This path still enters the Controller's mutating apply
                    // API. Only receipt observation is guaranteed read-only.
                    #[cfg(feature = "fs-store")]
                    state.ensure_worker_removal_not_frozen(worker_ref.worker_id)?;
                    let backend = state.execution_backend.clone().ok_or_else(|| {
                        RuntimeError::ExecutionBackendUnavailable {
                            message: "reserved live apply evidence requires its Controller".into(),
                        }
                    })?;
                    drop(state);
                    if let Some(pending) = &pending {
                        verify_route_owner(&backend, worker_ref, pending)?;
                    }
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
        // Projection-only operations include the separate grant cleanup path;
        // only the source-bound path can publish a reserved route.
        #[cfg(feature = "fs-store")]
        if reserved_live_change {
            state.ensure_worker_removal_not_frozen(worker_ref.worker_id)?;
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
            let backend =
                backend
                    .as_ref()
                    .ok_or_else(|| RuntimeError::ExecutionBackendUnavailable {
                        message: "reserved live Workdir change requires a Controller backend"
                            .into(),
                    })?;
            if let Some(pending) = &pending {
                verify_route_owner(backend, worker_ref, pending)?;
            }
            backend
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
        let receipt = Receipt {
            worker_ref: runtime_api::WorkerRef {
                worker_id: worker_ref.worker_id,
            },
            request,
            resulting_generation: candidate.workdir_attachments_guard.generation.clone(),
        };
        if pending.is_some() {
            candidate.workdir_attachments_guard.route_apply = Some(receipt.clone());
        } else {
            candidate.workdir_attachments_guard.owners.insert(
                receipt.request.request_id.clone(),
                WorkdirAttachmentsOwner {
                    workspace_id: candidate.workspace_id.clone(),
                    receipt: receipt.clone(),
                    source_bound: false,
                    settled: false,
                },
            );
        }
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
        let mut guard = worker.workdir_attachments_guard.clone();
        let mut consistent = true;
        #[cfg(feature = "fs-store")]
        if let Some(store) = state.fs_store() {
            // Read/sync only. Never adopt canonical memory or replay a change.
            let (observed, matches) = store.reconcile_worker_record(&worker.persisted_record())?;
            if observed.workspace_id != worker.workspace_id {
                return Ok(OperationObservation {
                    worker_ref: runtime_api::WorkerRef {
                        worker_id: worker_ref.worker_id,
                    },
                    request,
                    result: Outcome::Unconfirmed,
                    current_generation: None,
                });
            }
            guard = observed.workdir_attachments_guard;
            consistent = matches;
        }
        let mut result = guard.observation(worker_ref, &worker.workspace_id, &request);
        let pending = guard
            .pending_route
            .filter(|pending| pending.request == request);
        let mut current_generation = consistent.then(|| guard.generation.clone());
        let backend = state.execution_backend.clone();
        drop(state);
        if let Some(pending) = pending {
            // A retained fence alone (particularly a legacy pre-dispatch entry)
            // does not establish live admission or current apply evidence.
            let live = (|| {
                let backend = backend.as_ref()?;
                verify_route_owner(backend, worker_ref, &pending).ok()?;
                backend
                    .admitted_workdir_change_applied(worker_ref, &request)
                    .ok()?
            })();
            match (&result, live) {
                (Outcome::ReservationPending, Some(false)) => {}
                (Outcome::Receipt { receipt }, Some(true))
                    if receipt.resulting_generation == guard.generation =>
                {
                    // A canonical read after rename can be newer than memory.
                    // Here both exact canonical apply and its live route agree.
                    current_generation = Some(guard.generation);
                }
                (Outcome::Conflict, _) => {}
                _ => {
                    result = Outcome::Unconfirmed;
                    current_generation = None;
                }
            }
        } else if scope.is_some()
            && matches!(result, Outcome::Absent)
            && guard.generation == request.expected_generation
            && let Some(backend) = backend
        {
            // The Router can be ahead of the canonical fence if saving that
            // fence failed. Report only the exact live admission, never guess
            // that an applied-but-unsaved route is safe to release.
            match backend.admitted_workdir_change_applied(worker_ref, &request) {
                Ok(Some(false)) => result = Outcome::ReservationPending,
                Ok(None) => {}
                Ok(Some(true)) | Err(_) => {
                    result = Outcome::Unconfirmed;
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
        self.observe_worker_workdir_attachments_with_scope(worker_ref, attachments, None, false)
    }

    pub fn observe_worker_workdir_attachments_state_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> Result<runtime_api::WorkerWorkdirAttachmentsObservation, RuntimeError> {
        self.observe_worker_workdir_attachments_with_scope(
            worker_ref,
            attachments,
            Some(scope),
            false,
        )
    }
}

#[cfg(all(test, feature = "fs-store"))]
mod removal_tests {
    use super::*;
    use crate::retention::{DiagnosticsDisposition, SessionDisposition};
    use session_store::WorkerMetadataStore;
    use session_store::worker_sources::{WorkerSessionOwner, WorkerSessionSources};

    #[test]
    fn removal_freeze_excludes_live_workdir_changes_but_not_history() {
        let root = tempfile::tempdir().unwrap();
        let runtime = Runtime::with_fs_store(FsRuntimeStoreOptions::new(root.path())).unwrap();
        runtime.bind_runtime_identity("runtime").unwrap();
        let scope = RuntimeWorkspaceScope::new("workspace", "server");
        runtime
            .lock()
            .unwrap()
            .ensure_workspace_owner(&scope, true)
            .unwrap();
        let worker_id = WorkerId::now_v7();
        let worker = WorkerRef::new(worker_id);
        let owner = WorkerSessionSources::new(
            root.path(),
            WorkerSessionOwner {
                workspace_id: scope.workspace_id.clone(),
                worker_id: worker_id.to_string(),
            },
        )
        .unwrap();
        let name = crate::worker_backend::ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(
            &worker,
        );
        let mut metadata = session_store::WorkerMetadata::new(
            &name,
            Some(session_store::WorkerActiveSegmentRef::pending_segment(
                session_store::new_session_id(),
            )),
        );
        metadata.workspace_id = Some(scope.workspace_id.clone());
        session_store::WorkerAggregateStore::new(owner.worker_root(), name)
            .unwrap()
            .write(&metadata)
            .unwrap();

        let mut guard = WorkdirAttachmentsGuard::default();
        let generation = guard.generation.clone();
        let reservation = |id: &str| runtime_api::WorkerWorkdirRouteReservationRequest {
            request: Request {
                request_id: id.into(),
                expected_generation: generation.clone(),
                logical_workdir_attachments: Vec::new(),
            },
            alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
            expected_runtime_owner: "old-controller".into(),
            expected_route_generation: None,
        };
        let rejected = reservation("rejected");
        let mut legacy = serde_json::to_value(&guard).unwrap();
        legacy["rejected_routes"] = serde_json::json!({ "rejected": rejected.clone() });
        guard = serde_json::from_value(legacy.clone()).unwrap();
        assert!(
            serde_json::to_value(&guard)
                .unwrap()
                .get("rejected_routes")
                .is_none()
        );
        let receipt = Receipt {
            worker_ref: runtime_api::WorkerRef { worker_id },
            request: Request {
                expected_generation: "old-generation".into(),
                ..reservation("applied").request
            },
            resulting_generation: generation.clone(),
        };
        guard.owners.insert(
            "applied".into(),
            WorkdirAttachmentsOwner {
                workspace_id: Some(scope.workspace_id.clone()),
                receipt: receipt.clone(),
                source_bound: true,
                settled: true,
            },
        );
        let install = |guard| {
            let mut state = runtime.lock().unwrap();
            let record = PersistedWorkerRecord {
                cancel_results: BTreeMap::new(),
                workdir_attachments_guard: guard,
                restore_guard: RestoreGuard::default(),
                worker_ref: worker.clone(),
                worker_id,
                workspace_id: Some(scope.workspace_id.clone()),
                profile: ProfileSelector::Builtin("default".into()),
                display_name: None,
                profile_source: ProfileSourceArchiveRef {
                    id: "test-profile".into(),
                    digest: "test-digest".into(),
                    size_bytes: 0,
                    source_graph: crate::profile_archive::ProfileSourceGraphSummary {
                        source_count: 0,
                        total_source_bytes: 0,
                        entrypoints: BTreeMap::new(),
                        import_count: 0,
                    },
                },
                config_bundle: None,
                created_at_ms: None,
                status: WorkerStatus::Stopped,
                last_finished_submission_request_id: None,
                execution_state: PersistedWorkerExecutionState::Stopped(None),
                workdir_attachments: Vec::new(),
                logical_workdir_attachments: Vec::new(),
            };
            state
                .fs_store()
                .unwrap()
                .write_worker_record(&record)
                .unwrap();
            state
                .workers
                .insert(worker_id, WorkerRecord::from_persisted(record));
        };
        let removal = WorkerRetentionExecutionRequest {
            operation_id: "remove-worker".into(),
            input_fingerprint: "remove-worker-input".into(),
            archive_id: None,
            workspace_id: scope.workspace_id.clone(),
            source_runtime_id: "runtime".into(),
            worker_id,
            source_created_at: "2026-01-01T00:00:00Z".into(),
            removed_at: "2026-01-01T01:00:00Z".into(),
            effective_profile: None,
            retention_class: None,
            policy_id: "removal-policy".into(),
            session_disposition: SessionDisposition::Purge,
            diagnostics_disposition: DiagnosticsDisposition::Purge,
        };
        let freeze = || runtime.freeze_worker_removal_scoped(&scope, &removal);
        let reserve =
            |request| runtime.reserve_source_bound_workdir_change_scoped(&scope, &worker, request);
        let observe = |request| {
            runtime
                .observe_worker_workdir_attachments_operation_scoped(&scope, &worker, request)
                .unwrap()
                .result
        };
        let fresh = reservation("fresh");
        install(guard.clone());
        assert!(matches!(
            reserve(fresh.clone()),
            Err(RuntimeError::ExecutionBackendUnavailable { .. })
        ));
        assert_eq!(observe(fresh.request.clone()), Outcome::Absent);

        // A cold, pre-upgrade pending value cannot be assumed to be history.
        let mut legacy_pending = guard.clone();
        legacy_pending.pending_route = Some(fresh.clone());
        install(legacy_pending);
        assert_eq!(observe(fresh.request.clone()), Outcome::Unconfirmed);
        assert!(
            matches!(freeze(), Err(RuntimeError::RecordingExecutionUnconfirmed { message }) if message.contains("Workdir route reservation"))
        );
        assert!(
            matches!(runtime.execute_worker_retention(&removal), Err(RuntimeError::RecordingExecutionUnconfirmed { message }) if message.contains("Workdir route reservation"))
        );
        assert!(!owner.freeze_path().exists());
        let held_source = root.path().join("held-worker-source");
        std::fs::rename(owner.worker_root(), &held_source).unwrap();
        let reconcile = || runtime.reconcile_completed_worker_retention_scoped(&scope, &removal);
        assert!(
            matches!(reconcile(), Err(RuntimeError::RecordingExecutionUnconfirmed { message }) if message.contains("Workdir route reservation"))
        );
        assert!(
            matches!(runtime.execute_worker_retention(&removal), Err(RuntimeError::RecordingExecutionUnconfirmed { message }) if message.contains("Workdir route reservation"))
        );
        assert!(
            runtime.lock().unwrap().workers[&worker_id]
                .workdir_attachments_guard
                .has_pending_route()
        );
        std::fs::rename(&held_source, owner.worker_root()).unwrap();
        assert_eq!(observe(fresh.request.clone()), Outcome::Unconfirmed);

        // Exercise actual old aggregate bytes, not only the new serializer:
        // rejection and settled receipt alone must not block removal preflight.
        install(guard);
        let worker_file = root
            .path()
            .join("workers")
            .join(worker_id.to_string())
            .join("worker.json");
        let mut record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&worker_file).unwrap()).unwrap();
        record["workdir_attachments_guard"]["rejected_routes"] = legacy["rejected_routes"].clone();
        std::fs::write(worker_file, serde_json::to_vec(&record).unwrap()).unwrap();
        let frozen = freeze().unwrap();
        assert_eq!(freeze().unwrap(), frozen);
        assert_eq!(observe(rejected.request), Outcome::Absent);
        assert_eq!(
            observe(receipt.request.clone()),
            Outcome::Settled {
                receipt: receipt.clone()
            }
        );
        let assert_frozen = |error| {
            assert!(
                matches!(error, RuntimeError::InvalidRequest(message) if message.contains("permanently frozen"))
            );
        };
        assert_frozen(reserve(fresh.clone()).unwrap_err());
        assert_frozen(
            runtime
                .reserve_worker_workdir_change_scoped(
                    &scope,
                    &worker,
                    crate::execution::WorkerWorkdirRouteChange {
                        request: fresh.request.clone(),
                        alias: fresh.alias,
                        expected_route_generation: None,
                        source: None,
                    },
                )
                .unwrap_err(),
        );
        for request in [fresh.request.clone(), receipt.request] {
            assert_frozen(
                runtime
                    .apply_reserved_worker_workdir_change_scoped(&scope, &worker, request)
                    .unwrap_err(),
            );
        }
        assert_eq!(observe(fresh.request), Outcome::Absent);

        // Once only settled history remains, source absence is sufficient.
        std::fs::rename(owner.worker_root(), &held_source).unwrap();
        let completed = reconcile().unwrap().unwrap();
        assert!(completed.source_removed);
        assert!(!runtime.lock().unwrap().workers.contains_key(&worker_id));
        assert_eq!(reconcile().unwrap(), Some(completed));
    }
}
