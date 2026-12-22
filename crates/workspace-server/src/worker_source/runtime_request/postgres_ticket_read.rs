//! Authorized Ticket detail from the shared PostgreSQL catalog. Stored facts
//! and currently observable author and MR information remain separate.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    sync::LazyLock,
    time::Duration,
};

use merge_request::{MergeRequest, MergeRequestError};
use serde::Deserialize;
use server_api::{MergeRequestRefDiagnostic, RequestActor, TicketDetail, TicketShowRequest};
use ticket::{
    TicketCaseHistoryEntry, TicketConversationPrincipal, TicketError, TicketEvent,
    TicketParentLink, TicketReference, TicketRelation, TicketState, TicketTarget, WorkspaceTag,
    relation_view_from_records,
};
use tokio::time::{Instant, timeout_at};
use tokio_postgres::Transaction;

use super::{require_workspace_access, unavailable};
use crate::{
    Error, Result,
    authority::{TicketSourceCommitResolver, UnresolvedTicketSourceCommitResolver},
    records,
    store::{RepositoryRecord, WorkspaceRuntimeBinding},
    worker_source::PostgresCatalog,
};

#[derive(Debug, Deserialize)]
pub(crate) struct TicketCore {
    migration_origin: Option<server_api::TicketMigrationOrigin>,
    legacy_handoff: Option<ticket::TicketLegacyWorkflowSnapshot>,
    pub(crate) id: String,
    pub(crate) resource_key: String,
    pub(crate) title: String,
    slug: String,
    kind: String,
    status: String,
    labels: Vec<String>,
    workflow_state_explicit: bool,
    pub(crate) state: TicketState,
    pub(crate) priority: String,
    pub(crate) created_by: Option<String>,
    pub(crate) created_at: Option<String>,
    pub(crate) updated_at: Option<String>,
    pub(crate) readiness: Option<String>,
    pub(crate) queued_by: Option<String>,
    pub(crate) queued_at: Option<String>,
    pub(crate) resolution: Option<String>,
    pub(crate) risk_flags: Vec<String>,
    pub(crate) targets: Vec<TicketTarget>,
    pub(crate) initial_post: StoredEvent,
    pub(crate) events: Vec<StoredEvent>,
    pub(crate) closure_operation_key: Option<String>,
    pub(crate) case_history: Vec<TicketCaseHistoryEntry>,
    pub(crate) parent_link: TicketParentLink,
    pub(crate) tags: Vec<WorkspaceTag>,
    pub(crate) artifacts: Vec<String>,
    pub(crate) related_workers: server_api::TicketRelatedWorkersResponse,
    pub(super) merge_requests: Vec<StoredMergeRequest>,
    relation_facts: Vec<RelationFact>,
    missing_repository: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RelationFact {
    record: TicketRelation,
    peer_id: String,
    peer_state: Option<TicketState>,
    peer_resource_key: Option<String>,
}

impl TicketCore {
    pub(super) fn into_ticket(self) -> ticket::Ticket {
        let current_closure = ticket::current_ticket_closure(self.state, &self.case_history);
        let states = self
            .relation_facts
            .iter()
            .filter_map(|fact| Some((fact.peer_id.clone(), fact.peer_state?)))
            .collect::<HashMap<_, _>>();
        let edges = self
            .relation_facts
            .into_iter()
            .map(|fact| fact.record)
            .collect::<Vec<_>>();
        let relations = relation_view_from_records(&self.id, &edges, &states);
        ticket::Ticket {
            tags: self.tags,
            meta: ticket::TicketMeta {
                id: self.id,
                resource_key: Some(self.resource_key),
                slug: self.slug,
                title: self.title,
                status: ticket::ExtensibleTicketStatus::from(self.status.as_str()),
                kind: self.kind,
                priority: self.priority,
                labels: self.labels,
                created_at: self.created_at,
                created_by: self.created_by,
                updated_at: self.updated_at,
                readiness: self.readiness,
                risk_flags: self.risk_flags,
                workflow_state: self.state,
                workflow_state_explicit: self.workflow_state_explicit,
                queued_by: self.queued_by,
                queued_at: self.queued_at,
                targets: self.targets,
                raw: BTreeMap::new(),
            },
            document: ticket::TicketDocument {
                body: self.initial_post.body.clone().into(),
                raw_frontmatter: BTreeMap::new(),
            },
            events: std::iter::once(self.initial_post.into_domain(true))
                .chain(
                    self.events
                        .into_iter()
                        .map(|event| event.into_domain(false)),
                )
                .collect(),
            artifacts: self
                .artifacts
                .into_iter()
                .map(|path| ticket::TicketArtifactRef {
                    relative_path: path.into(),
                })
                .collect(),
            relations,
            resolution: self.resolution.map(Into::into),
            closure_operation_key: self.closure_operation_key,
            current_closure,
            case_history: self.case_history,
            legacy_workflow_snapshot: self.legacy_handoff,
        }
    }

    pub(crate) fn relations(&self) -> records::TicketRelationView {
        let states = self
            .relation_facts
            .iter()
            .filter_map(|fact| Some((fact.peer_id.clone(), fact.peer_state?)))
            .collect::<HashMap<_, _>>();
        let forward = self
            .relation_facts
            .iter()
            .map(|fact| fact.record.clone())
            .collect::<Vec<_>>();
        let keys = self
            .relation_facts
            .iter()
            .filter_map(|fact| Some((fact.peer_id.as_str(), fact.peer_resource_key.as_deref()?)))
            .collect::<HashMap<_, _>>();
        let resolve = |id: &str| keys.get(id).map(|key| (*key).to_owned());
        let mut view = records::ticket_relation_view_from_domain(relation_view_from_records(
            &self.id, &forward, &states,
        ));
        for edge in &mut view.outgoing {
            edge.target_resource_key = resolve(&edge.target);
        }
        for edge in &mut view.incoming {
            edge.source_resource_key = resolve(&edge.source_ticket);
        }
        for blocker in &mut view.blockers {
            blocker.blocking_resource_key = resolve(&blocker.blocking_ticket);
        }
        view
    }
}

/// Store facts, before author and conversation presentation.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct StoredEvent {
    pub(crate) event_ref: String,
    pub(crate) kind: String,
    pub(crate) author: Option<String>,
    pub(crate) at: Option<String>,
    pub(crate) status: Option<String>,
    pub(crate) from_state: Option<String>,
    pub(crate) to_state: Option<String>,
    pub(crate) reason: Option<String>,
    pub(crate) state_field: Option<String>,
    pub(crate) heading: Option<String>,
    pub(crate) body: String,
    pub(crate) edited_at: Option<String>,
    pub(crate) edited_by: Option<String>,
    pub(crate) attributes: BTreeMap<String, String>,
    pub(crate) references: Vec<TicketReference>,
}

// Match the unparameterized Worker participation page in SQLite Ticket detail.
pub(super) const DETAIL_RELATED_WORKERS_LIMIT: i64 = 50;
const CORE_SQL: &str = include_str!("postgres_ticket_read.sql");

// Use the same projection with an exact ID for bounded query candidates and
// for writers that already resolved an external reference under a lock.
fn core_sql_by_id(id_sql: &str) -> String {
    let (_, projection) = CORE_SQL
        .split_once("), events AS (")
        .expect("Ticket core SQL must have an events projection after selection");
    format!(
        "WITH selected AS (
            SELECT t.* FROM typed_tickets t
            WHERE t.workspace_id=$1 AND t.ticket_id={id_sql}
         ), events AS ({projection}"
    )
}

pub(super) fn candidate_core_sql() -> String {
    core_sql_by_id("candidate.ticket_id")
}

impl PostgresCatalog {
    #[cfg(test)]
    pub(crate) async fn read_ticket_core(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
    ) -> Result<TicketCore> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                load_core(tx, workspace, reference).await
            })
            .await
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct StoredMergeRequest {
    repository_key: Option<String>,
    request: merge_request::MergeRequest,
    thread: Vec<StoredMergeRequestEvent>,
}

#[derive(Debug, Deserialize)]
struct StoredMergeRequestEvent {
    kind: String,
    payload: String,
    sequence: u64,
}

impl StoredMergeRequest {
    pub(super) fn into_domain(self) -> Result<(merge_request::MergeRequest, String)> {
        let mut request = self.request;
        let repository_key = self
            .repository_key
            .ok_or_else(|| Error::UnknownRepository(request.repository_id.clone()))?;
        request.thread = self
            .thread
            .into_iter()
            .map(|stored| {
                let event = merge_request::MergeRequestThreadEvent::decode_stored(
                    &stored.kind,
                    &stored.payload,
                )
                .map_err(|_| Error::Store("invalid stored Merge Request thread event".into()))?;
                if event.sequence() != stored.sequence {
                    return Err(Error::Store(
                        "inconsistent stored Merge Request thread sequence".into(),
                    ));
                }
                Ok(event)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((request, repository_key))
    }
}

pub(super) async fn load_core(
    tx: &Transaction<'_>,
    workspace: &str,
    reference: &str,
) -> Result<TicketCore> {
    load_core_with(tx, workspace, reference, CORE_SQL).await
}

pub(super) async fn load_core_by_id(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
) -> Result<TicketCore> {
    static EXACT_ID_CORE_SQL: LazyLock<String> = LazyLock::new(|| core_sql_by_id("$2"));
    load_core_with(tx, workspace, id, &EXACT_ID_CORE_SQL).await
}

async fn load_core_with(
    tx: &Transaction<'_>,
    workspace: &str,
    lookup: &str,
    sql: &str,
) -> Result<TicketCore> {
    let row = tx
        .query_opt(sql, &[&workspace, &lookup, &DETAIL_RELATED_WORKERS_LIMIT])
        .await
        .map_err(unavailable)?
        .ok_or_else(|| TicketError::NotFound(lookup.to_owned()))?;
    let encoded: &str = row.try_get(0).map_err(unavailable)?;
    TicketCore::decode(encoded)
}

impl TicketCore {
    pub(super) fn decode(encoded: &str) -> Result<Self> {
        let core: Self = serde_json::from_str(encoded)
            .map_err(|_| Error::Store("incomplete or invalid stored Ticket core".into()))?;
        if let Some(repository) = &core.missing_repository {
            return Err(Error::UnknownRepository(repository.clone()));
        }
        if core.initial_post.kind != "comment" {
            return Err(Error::Store("invalid stored Ticket initial post".into()));
        }
        if core.parent_link.observation.parent_ticket_id.as_deref()
            != core
                .parent_link
                .parent
                .as_ref()
                .map(|parent| parent.id.as_str())
        {
            return Err(Error::Store("incomplete stored Ticket parent link".into()));
        }
        Ok(core)
    }

    pub(super) async fn into_query_detail<F>(
        self,
        tx: &Transaction<'_>,
        workspace: &str,
        sources: &mut TicketSourceReads<'_>,
        observe: &(impl Fn(RepositoryRecord, String, String) -> F + Sync),
    ) -> Result<(TicketDetail, String, Vec<TicketEvent>)>
    where
        F: Future<Output = TicketSourceObservation> + Send,
    {
        let body = self.initial_post.body.clone();
        let events = std::iter::once(self.initial_post.clone().into_domain(true))
            .chain(
                self.events
                    .iter()
                    .cloned()
                    .map(|event| event.into_domain(false)),
            )
            .collect();
        let detail = self
            .into_detail_with_sources(
                tx,
                workspace,
                TicketShowRequest::default(),
                sources,
                observe,
            )
            .await?;
        Ok((detail, body, events))
    }
}

impl StoredEvent {
    pub(super) fn into_domain(self, is_initial: bool) -> TicketEvent {
        TicketEvent {
            event_ref: self.event_ref,
            is_initial,
            edited_at: self.edited_at,
            edited_by: self.edited_by,
            kind: self.kind.as_str().into(),
            author: self.author,
            at: self.at,
            status: self.status,
            from: self.from_state,
            to: self.to_state,
            reason: self.reason,
            state_field: self.state_field,
            heading: self.heading,
            body: self.body.into(),
            references: self.references,
            attributes: self.attributes,
        }
    }
}

pub(super) type TicketSourceObservation = std::result::Result<String, MergeRequestRefDiagnostic>;

/// Observations scoped to the authorized read transaction. Cache only the
/// provider result; check the Ticket link and current MR for every use.
pub(super) struct TicketSourceReads<'a> {
    binding: Option<&'a WorkspaceRuntimeBinding>,
    binding_is_current: Option<bool>,
    provider_deadline: Instant,
    config_digest: Option<String>,
    refs: HashMap<(String, String), TicketSourceObservation>,
}

impl<'a> TicketSourceReads<'a> {
    pub(super) fn new(binding: Option<&'a WorkspaceRuntimeBinding>, db_budget: Duration) -> Self {
        Self {
            binding,
            binding_is_current: None,
            // Reserve time for PostgreSQL rechecks and completion. Provider
            // timeout is unavailable evidence, not a database timeout.
            provider_deadline: Instant::now() + db_budget / 2,
            config_digest: None,
            refs: HashMap::new(),
        }
    }

    async fn read<F>(
        &mut self,
        tx: &Transaction<'_>,
        workspace: &str,
        ticket_id: &str,
        request: &MergeRequest,
        observe: &(impl Fn(RepositoryRecord, String, String) -> F + Sync),
    ) -> Result<Option<TicketSourceObservation>>
    where
        F: Future<Output = TicketSourceObservation> + Send,
    {
        use super::super::{mr, workspace_bootstrap};

        let Some(selector) = request
            .selector_from
            .as_deref()
            .filter(|_| request.state.is_open())
        else {
            // The shared interpreter handles missing selectors and terminal states.
            return Ok(None);
        };
        let Some(binding) = self.binding.filter(|binding| {
            binding.workspace_id == workspace
                && binding.revoked_at.is_none()
                && request
                    .current_worker()
                    .and_then(|event| event.worker.as_ref())
                    .is_some_and(|worker| worker.runtime_id == binding.runtime_id)
        }) else {
            return Ok(None);
        };
        if request.workspace_id != workspace || !request.ticket_ids.iter().any(|id| id == ticket_id)
        {
            return Ok(Some(changed_source()));
        }
        let binding_is_current = match self.binding_is_current {
            Some(current) => current,
            None => {
                let current = tx
                    .query_opt(
                        "SELECT 1 FROM workspace_runtime_bindings
                         WHERE workspace_id=$1 AND runtime_id=$2 AND binding_id=$3
                           AND revoked_at IS NULL AND authentication_mode='workspace_identity'
                         FOR SHARE",
                        &[&workspace, &binding.runtime_id, &binding.binding_id],
                    )
                    .await
                    .map_err(unavailable)?
                    .is_some();
                self.binding_is_current = Some(current);
                current
            }
        };
        if !binding_is_current {
            return Ok(None);
        }

        let key = (request.repository_id.clone(), selector.to_owned());
        if let Some(cached) = self.refs.get(&key) {
            return Ok(Some(if same_mr_snapshot(tx, workspace, request).await? {
                cached.clone()
            } else {
                changed_source()
            }));
        }
        if Instant::now() >= self.provider_deadline {
            return Ok(Some(source_timeout()));
        }
        if tx
            .query_opt(
                "SELECT 1 FROM repositories WHERE workspace_id=$1 AND repository_id=$2 FOR SHARE",
                &[&workspace, &request.repository_id],
            )
            .await
            .map_err(unavailable)?
            .is_none()
        {
            return Ok(Some(changed_source()));
        }
        let repository = mr::repository_for_mr(tx, request).await?;
        let digest = match &self.config_digest {
            Some(digest) => digest.clone(),
            None => {
                let digest = workspace_bootstrap::read_config(tx, workspace)
                    .await?
                    .projection_digest;
                self.config_digest = Some(digest.clone());
                digest
            }
        };
        if !same_mr_snapshot(tx, workspace, request).await? {
            return Ok(Some(changed_source()));
        }
        let observation = if Instant::now() >= self.provider_deadline {
            source_timeout()
        } else {
            timeout_at(
                self.provider_deadline,
                observe(repository, digest, selector.to_owned()),
            )
            .await
            .unwrap_or_else(|_| source_timeout())
        };
        // Reject a response if the linked MR snapshot changed during the
        // observation, without locking MR writers over the provider call.
        if !same_mr_snapshot(tx, workspace, request).await? {
            return Ok(Some(changed_source()));
        }
        self.refs.insert(key, observation.clone());
        Ok(Some(observation))
    }
}

async fn same_mr_snapshot(
    tx: &Transaction<'_>,
    workspace: &str,
    expected: &MergeRequest,
) -> Result<bool> {
    match super::super::mr_read::get(tx, workspace, &expected.merge_request_id).await {
        Ok(current) => Ok(&current == expected),
        Err(Error::MergeRequest(MergeRequestError::NotFound)) => Ok(false),
        Err(error) => Err(error),
    }
}

fn changed_source() -> TicketSourceObservation {
    Err(MergeRequestRefDiagnostic {
        code: "source_ref_mr_mismatch".into(),
        message: "The linked Merge Request changed during source observation".into(),
    })
}

fn source_timeout() -> TicketSourceObservation {
    Err(MergeRequestRefDiagnostic {
        code: "source_ref_provider_timeout".into(),
        message: "Ticket source observation exceeded the provider deadline".into(),
    })
}

struct ObservedTicketSource(TicketSourceObservation);

impl TicketSourceCommitResolver for ObservedTicketSource {
    fn resolve_source_commit(
        &self,
        _ticket_id: &str,
        _merge_request_id: &str,
        _repository_id: &str,
        _selector: &str,
    ) -> TicketSourceObservation {
        self.0.clone()
    }
}

impl PostgresCatalog {
    pub(crate) async fn read_ticket_detail(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        request: TicketShowRequest,
    ) -> Result<TicketDetail> {
        self.read_ticket_detail_with_source(
            workspace,
            actor,
            reference,
            request,
            None,
            |_, _, _| std::future::ready(changed_source()),
        )
        .await
    }

    pub(crate) async fn read_ticket_detail_with_source<F>(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        request: TicketShowRequest,
        binding: Option<&WorkspaceRuntimeBinding>,
        observe: impl Fn(RepositoryRecord, String, String) -> F + Sync,
    ) -> Result<TicketDetail>
    where
        F: Future<Output = TicketSourceObservation> + Send,
    {
        let mut sources = TicketSourceReads::new(binding, self.pool().budget);
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                // Materialize related facts in one statement after the authority locks.
                let core = load_core(tx, workspace, reference).await?;
                let mut detail = core
                    .into_detail_with_sources(tx, workspace, request, &mut sources, &observe)
                    .await?;
                project_post_identities(tx, workspace, &mut detail).await?;
                super::edit::project_editable(actor, &mut detail)?;
                Ok(detail)
            })
            .await
    }
}

pub(super) async fn project_post_identities(
    tx: &Transaction<'_>,
    workspace: &str,
    detail: &mut TicketDetail,
) -> Result<()> {
    let mut posts = std::iter::once(&mut detail.initial_post)
        .chain(detail.events.iter_mut())
        .collect::<Vec<_>>();
    project_posts(tx, workspace, &detail.id, &mut posts).await
}

pub(super) async fn project_posts(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
    posts: &mut [&mut server_api::TicketEventDetail],
) -> Result<()> {
    use crate::authority::ticket_post_identity::{apply_worker_keys, worker_identities};
    use crate::server::ticket_conversation;

    let read_posts = || posts.iter().map(|post| &**post);
    let workers = worker_identities(read_posts());
    let resource_ids = workers
        .iter()
        .map(crate::store::worker_resource_id)
        .collect::<Vec<_>>();
    let mut retained = BTreeMap::new();
    if !resource_ids.is_empty() {
        let rows = tx.query("SELECT resource_id,resource_key FROM workspace_resource_keys
                    WHERE workspace_id=$1 AND resource_kind='worker' AND resource_id=ANY($2::text[])",
                &[&workspace, &resource_ids]).await.map_err(unavailable)?;
        for row in rows {
            retained.insert(
                row.try_get::<_, String>(0).map_err(unavailable)?,
                row.try_get::<_, String>(1).map_err(unavailable)?,
            );
        }
    }
    let keys = workers
        .into_iter()
        .zip(resource_ids)
        .filter_map(|(worker, id)| Some((worker, retained.remove(&id)?)))
        .collect();
    let users = read_posts()
        .flat_map(ticket_conversation::post_principals)
        .filter_map(|principal| match principal {
            TicketConversationPrincipal::User { account_id } => Some(account_id),
            TicketConversationPrincipal::Subject { .. } => None,
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let labels = super::super::membership::visible_account_labels(tx, workspace, &users).await?;
    for post in posts {
        apply_worker_keys(std::iter::once(&mut **post), &keys);
        ticket_conversation::project_post_labels(workspace, id, post, |principal| {
            match principal {
                TicketConversationPrincipal::User { account_id } => labels.get(account_id).cloned(),
                // Catalog startup has no configured Subject authority. Preserve the
                // saved Principal and post, but do not disclose a current Subject name.
                TicketConversationPrincipal::Subject { .. } => None,
            }
        });
    }
    Ok(())
}

impl TicketCore {
    pub(super) fn into_detail(mut self, request: TicketShowRequest) -> Result<TicketDetail> {
        let merge_requests = std::mem::take(&mut self.merge_requests)
            .into_iter()
            .map(|stored| Ok((stored.into_domain()?, None)))
            .collect::<Result<Vec<_>>>()?;
        self.project_detail(request, merge_requests)
    }

    pub(super) async fn into_detail_with_sources<F>(
        mut self,
        tx: &Transaction<'_>,
        workspace: &str,
        request: TicketShowRequest,
        sources: &mut TicketSourceReads<'_>,
        observe: &(impl Fn(RepositoryRecord, String, String) -> F + Sync),
    ) -> Result<TicketDetail>
    where
        F: Future<Output = TicketSourceObservation> + Send,
    {
        let mut merge_requests = Vec::with_capacity(self.merge_requests.len());
        for stored in std::mem::take(&mut self.merge_requests) {
            let (mr, repository_key) = stored.into_domain()?;
            let source = sources.read(tx, workspace, &self.id, &mr, observe).await?;
            merge_requests.push(((mr, repository_key), source));
        }
        self.project_detail(request, merge_requests)
    }

    fn project_detail(
        self,
        request: TicketShowRequest,
        linked: Vec<((MergeRequest, String), Option<TicketSourceObservation>)>,
    ) -> Result<TicketDetail> {
        use crate::authority::{
            ticket_event_detail, ticket_event_page, ticket_evidence_event, ticket_evidence_summary,
            ticket_merge_request_summary, ticket_requirement_approved,
            ticket_write_target_repository_keys,
        };
        let relations = self.relations();
        let content_digest = ticket::ticket_content_digest_for_parts(
            &self.id,
            &self.title,
            &self.initial_post.body,
            &self.targets,
        );
        let initial_post = ticket_event_detail(0, &self.initial_post.into_domain(true));
        let body = initial_post.body.clone().unwrap_or_default();
        let body_truncated = initial_post.body_truncated;
        let event_count = self.events.len();
        let (range, event_page) = ticket_event_page(request, event_count)?;
        let mut implementation_reports = Vec::new();
        let mut events = Vec::with_capacity(range.len());
        for (sequence, stored) in self.events.into_iter().enumerate() {
            let event = stored.into_domain(false);
            if event.kind == ticket::TicketEventKind::ImplementationReport {
                implementation_reports.push(ticket_evidence_event(sequence, &event));
            }
            if range.contains(&sequence) {
                events.push(ticket_event_detail(sequence, &event));
            }
        }
        let mut requests = Vec::with_capacity(linked.len());
        let mut merge_requests = Vec::with_capacity(linked.len());
        for ((mr, repository_key), source) in linked {
            let observed = source.map(ObservedTicketSource);
            let resolver = observed.as_ref().map_or(
                &UnresolvedTicketSourceCommitResolver as &dyn TicketSourceCommitResolver,
                |observed| observed,
            );
            merge_requests.push(ticket_merge_request_summary(
                resolver,
                &self.id,
                &mr,
                repository_key,
            ));
            requests.push(mr);
        }
        let approved = ticket_requirement_approved(&requests, &merge_requests, &content_digest);
        let evidence = ticket_evidence_summary(
            &ticket_write_target_repository_keys(&self.targets),
            &merge_requests,
            approved,
        );
        let merge_request = (merge_requests.len() == 1).then(|| merge_requests[0].clone());
        let current_closure = ticket::current_ticket_closure(self.state, &self.case_history);
        Ok(TicketDetail {
            migration_origin: self.migration_origin,
            parent_link: self.parent_link,
            created_by: self.created_by,
            initial_post,
            id: self.id,
            tags: self.tags,
            resource_key: self.resource_key,
            title: self.title,
            state: self.state.into(),
            readiness: self.readiness,
            priority: self.priority,
            created_at: self.created_at,
            updated_at: self.updated_at,
            content_digest,
            queued_by: self.queued_by,
            queued_at: self.queued_at,
            targets: self.targets,
            risk_flags: self.risk_flags,
            body,
            body_truncated,
            event_count,
            events,
            event_page,
            artifact_count: self.artifacts.len(),
            artifacts: self.artifacts,
            relations,
            implementation_reports,
            related_workers: self.related_workers,
            action_eligibility: server_api::TicketActionEligibility {
                can_set_parent: false,
            },
            merge_requests,
            merge_request,
            evidence,
            resolution: self.resolution,
            record_source: "postgres_yoi_ticket".into(),
            closure_operation_key: self.closure_operation_key,
            current_closure,
            legacy_handoff: self.legacy_handoff,
            closure_history: self.case_history,
        })
    }
}
