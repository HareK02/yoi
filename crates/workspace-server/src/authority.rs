//! Projects Workspace Tickets from domain records to API resources.
//!
//! Normal Backend reads use Workspace-scoped SQLite/domain authority, not a Ticket backend
//! chosen from Worker cwd or legacy repository file layouts. The ticket crate owns case state,
//! content, relations and Worker involvement. Workspace composes those schemas and
//! builds bounded detail, thread, relation, and evidence projections, not full
//! execution sessions as substitute records for domain decisions.
//!
//! Unobservable open MR sources are unknown; past review refs do not imply current commits.
//! Evidence filters use current projections excluding closed MRs: commit requires a settled source;
//! approved_review requires approval tied to the current Ticket content digest and all target MR
//! sources/results. Merged MRs use stored integration evidence, so provider outages alone do not
//! invalidate approval. Evidence is a read-side attestation, never a case-close gate.
//! An MRless Ticket has no applicable MR evidence, not missing review merely because it is closed.
//! Evidence predicates use the full projection after observation; bounded candidate scans can
//! return an empty page with more candidates. Continue its cursor rather than assuming exhaustion.

use std::{path::PathBuf, sync::Arc};

#[cfg(test)]
use chrono::{DateTime, Utc};
use merge_request::{
    MergeRequest, MergeRequestState, MergeRequestStore, MergeRequestThreadEvent, ReviewDecision,
};
use rusqlite::{OptionalExtension, params, params_from_iter, types::Value as SqlValue};

use ticket::{
    SqliteTicketBackend, SqliteTicketListCursor, SqliteTicketListItem, SqliteTicketListPageQuery,
    TicketBackend, TicketEvent, TicketIdOrSlug, TicketState, TicketWorkspaceActionPriority,
    project_ticket_workspace_item,
};

use crate::records::{
    ProjectRecordList, QueryPage, TicketActionEligibility, TicketDetail, TicketEventDetail,
    TicketEvidenceEvent, TicketEvidenceSummary, TicketListProjectionRequest,
    TicketMergeRequestSummary, TicketMigrationOrigin, TicketQueryItem, TicketQueryRequest,
    TicketQueryResponse, TicketShowRequest, TicketSummary, TicketSummaryPage,
    ticket_relation_view_from_domain, truncate_body,
};
use crate::store::{ControlPlaneStore, SqliteWorkspaceStore, WorkspaceResourceKind};
use crate::{Error, Result};

#[path = "ticket_browse.rs"]
mod ticket_browse;
#[path = "ticket_post_identity.rs"]
pub(crate) mod ticket_post_identity;
pub(crate) use ticket_post_identity::project_worker_keys as project_ticket_post_worker_keys;

pub(crate) fn project_ticket_related_worker(
    store: &dyn ControlPlaneStore,
    workspace_id: &str,
    record: ticket::TicketRelatedWorkerRecord,
) -> Result<server_api::TicketRelatedWorkerResponse> {
    let worker =
        worker_runtime::identity::RuntimeWorkerRef::new(&record.runtime_id, &record.worker_id);
    let worker_resource_key = store.worker_resource_key(workspace_id, &worker)?;
    Ok(server_api::TicketRelatedWorkerResponse {
        record,
        worker_resource_key,
    })
}

pub(crate) fn project_ticket_related_workers(
    store: &dyn ControlPlaneStore,
    workspace_id: &str,
    page: ticket::TicketRelatedWorkersPage,
) -> Result<server_api::TicketRelatedWorkersResponse> {
    Ok(server_api::TicketRelatedWorkersResponse {
        workspace_id: page.workspace_id,
        ticket_id: page.ticket_id,
        items: page
            .items
            .into_iter()
            .map(|record| project_ticket_related_worker(store, workspace_id, record))
            .collect::<Result<_>>()?,
        next_cursor: page.next_cursor,
    })
}

const DETAIL_BODY_LIMIT: usize = 64 * 1024;
const TICKET_EVENT_LIMIT: usize = 100;
const TICKET_EVENT_BODY_LIMIT: usize = 16 * 1024;
const RECORD_SOURCE_WORKSPACE_SQLITE: &str = "workspace-sqlite";

/// Workspace-scoped runtime authority for project resources.
///
/// Normal Backend API handlers should depend on this authority abstraction, not
/// on legacy filesystem layouts. Filesystem readers belong in explicitly
/// temporary migration/repair tools and tests, not normal runtime authority paths.
pub trait WorkspaceAuthority: TicketAuthority {}

impl<T> WorkspaceAuthority for T where T: TicketAuthority {}

pub trait TicketAuthority {
    fn list_tickets(&self, limit: usize) -> Result<ProjectRecordList<TicketSummary>>;
    fn list_ticket_page(&self, request: TicketListProjectionRequest) -> Result<TicketSummaryPage>;
    fn query_tickets(&self, query: TicketQueryRequest) -> Result<TicketQueryResponse>;
    fn ticket(&self, id: &str) -> Result<TicketDetail>;
    fn show_ticket(&self, id: &str, query: TicketShowRequest) -> Result<TicketDetail>;
}

#[derive(Clone)]
struct AuthorityMergeRequestSource {
    store: SqliteWorkspaceStore,
}

impl merge_request::OpenAdmission for AuthorityMergeRequestSource {}

impl merge_request::RepositorySource for AuthorityMergeRequestSource {
    fn repository_belongs_to_workspace(
        &self,
        workspace_id: &str,
        repository_id: &str,
    ) -> std::result::Result<bool, String> {
        self.store
            .get_repository(workspace_id, repository_id)
            .map(|repository| repository.is_some())
            .map_err(|error| error.to_string())
    }
}

/// Resolve an open Merge Request source selector to its provider-published Git commit.
/// Ticket detail/query calls this for open requests only; merged requests use their
/// immutable recorded source/result commits and need no mutable branch observation.
pub trait TicketSourceCommitResolver: Send + Sync {
    fn resolve_source_commit(
        &self,
        ticket_id: &str,
        merge_request_id: &str,
        repository_id: &str,
        selector: &str,
    ) -> std::result::Result<String, server_api::MergeRequestRefDiagnostic>;
}

pub(crate) struct UnresolvedTicketSourceCommitResolver;

impl TicketSourceCommitResolver for UnresolvedTicketSourceCommitResolver {
    fn resolve_source_commit(
        &self,
        _ticket_id: &str,
        _merge_request_id: &str,
        _repository_id: &str,
        _selector: &str,
    ) -> std::result::Result<String, server_api::MergeRequestRefDiagnostic> {
        Err(server_api::MergeRequestRefDiagnostic {
            code: "source_ref_runtime_unavailable".into(),
            message: "No Runtime source observer is configured".into(),
        })
    }
}

#[derive(Clone)]
pub struct SqliteWorkspaceAuthority {
    workspace_id: String,
    store: SqliteWorkspaceStore,
    ticket_backend: SqliteTicketBackend,
    merge_request_store: Arc<MergeRequestStore>,
    source_commit_resolver: Arc<dyn TicketSourceCommitResolver>,
}

impl SqliteWorkspaceAuthority {
    pub fn new(database_path: impl Into<PathBuf>, workspace_id: impl Into<String>) -> Result<Self> {
        let database_path = database_path.into();
        let workspace_id = workspace_id.into();
        let store = SqliteWorkspaceStore::open(&database_path)?;
        Self::from_store(database_path, workspace_id, store)
    }

    // Normal API fixtures retain real Ticket/MR stores, but the Workspace schema
    // was verified when their pristine DB was prepared. Startup still uses new().
    #[cfg(test)]
    pub(crate) fn from_fixture_store(
        database_path: PathBuf,
        workspace_id: String,
        store: SqliteWorkspaceStore,
    ) -> Result<Self> {
        Self::from_store(database_path, workspace_id, store)
    }

    fn from_store(
        database_path: PathBuf,
        workspace_id: String,
        store: SqliteWorkspaceStore,
    ) -> Result<Self> {
        let merge_request_source = Arc::new(AuthorityMergeRequestSource {
            store: store.clone(),
        });
        Ok(Self {
            workspace_id: workspace_id.clone(),
            store,
            ticket_backend: SqliteTicketBackend::open_verified(
                database_path.clone(),
                workspace_id,
            )?,
            merge_request_store: Arc::new(
                MergeRequestStore::open(
                    database_path,
                    merge_request_source.clone(),
                    merge_request_source,
                )
                .map_err(|error| Error::Store(error.to_string()))?,
            ),
            source_commit_resolver: Arc::new(UnresolvedTicketSourceCommitResolver),
        })
    }

    pub fn with_source_commit_resolver(
        mut self,
        source_commit_resolver: Arc<dyn TicketSourceCommitResolver>,
    ) -> Self {
        self.source_commit_resolver = source_commit_resolver;
        self
    }

    fn normalize_parent_filter(
        &self,
        parent: &mut Option<ticket::TicketParentFilter>,
    ) -> Result<()> {
        if let Some(ticket::TicketParentFilter::Parent { ticket }) = parent {
            if ticket.trim().is_empty() {
                return Err(Error::InvalidInput(
                    "parent Ticket must not be blank".into(),
                ));
            }
            *ticket = self
                .store
                .resolve_resource_reference(
                    &self.workspace_id,
                    WorkspaceResourceKind::Ticket,
                    ticket,
                )?
                .ok_or_else(|| Error::Ticket(ticket::TicketError::NotFound(ticket.clone())))?;
        }
        Ok(())
    }

    fn query_ticket_candidates(
        &self,
        query: &TicketQueryRequest,
        page: &TicketQueryPage,
    ) -> Result<Vec<TicketQueryCandidate>> {
        let (sql, values) = ticket_query_candidate_sql(
            &self.workspace_id,
            query,
            page,
            TicketQueryDialect::Sqlite,
        )?;
        let values = values.into_iter().map(|value| match value {
            TicketQueryParam::Text(text) => SqlValue::Text(text),
            TicketQueryParam::Integer(number) => SqlValue::Integer(number),
        });
        self.store.with_conn(|connection| {
            if query.query.is_some() || matches!(page.sort, TicketQuerySort::Title) {
                use rusqlite::functions::FunctionFlags;
                // SQLite lower() only folds ASCII; the bounded scan needs the
                // same Unicode folding as the matching fields and snippets.
                connection.create_scalar_function(
                    "ticket_query_lower",
                    1,
                    FunctionFlags::SQLITE_UTF8
                        | FunctionFlags::SQLITE_DETERMINISTIC
                        | FunctionFlags::SQLITE_INNOCUOUS,
                    |ctx| {
                        Ok(ctx
                            .get::<Option<String>>(0)?
                            .map(|text| text.to_lowercase()))
                    },
                )?;
            }
            let mut statement = connection.prepare(&sql)?;
            let rows = statement.query_map(params_from_iter(values), |row| {
                Ok(TicketQueryCandidate::new(
                    page.sort,
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                ))
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    fn read_ticket_detail(
        &self,
        reference: &str,
        request: TicketShowRequest,
    ) -> Result<TicketDetail> {
        self.read_ticket_detail_with_backend(reference, request, &self.ticket_backend)
    }

    pub(crate) fn read_ticket_detail_with_backend(
        &self,
        reference: &str,
        request: TicketShowRequest,
        backend: &SqliteTicketBackend,
    ) -> Result<TicketDetail> {
        let id = self
            .store
            .resolve_resource_reference(
                &self.workspace_id,
                WorkspaceResourceKind::Ticket,
                reference,
            )?
            .ok_or_else(|| Error::Ticket(ticket::TicketError::NotFound(reference.to_string())))?;
        let ticket = backend.show(TicketIdOrSlug::Id(id))?;
        self.ticket_detail_from_ticket(ticket, request, backend)
    }

    fn ticket_migration_origin(&self, ticket_id: &str) -> Result<Option<TicketMigrationOrigin>> {
        self.store.with_conn(|connection| {
            Ok(connection.query_row(
                "SELECT objective_id, resource_key, state, created_at, updated_at FROM ticket_objective_origins WHERE workspace_id=?1 AND ticket_id=?2",
                params![self.workspace_id, ticket_id],
                |row| Ok(TicketMigrationOrigin {
                    objective_id: row.get(0)?,
                    resource_key: row.get(1)?,
                    state: row.get(2)?,
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                }),
            ).optional()?)
        })
    }

    fn ticket_detail_from_ticket(
        &self,
        ticket: ticket::Ticket,
        request: TicketShowRequest,
        backend: &SqliteTicketBackend,
    ) -> Result<TicketDetail> {
        let id = ticket.meta.id.as_str();
        let initial = ticket
            .events
            .iter()
            .find(|event| event.is_initial)
            .ok_or_else(|| Error::Store("Ticket initial post is missing".into()))?;
        let mut initial_post = ticket_event_detail(0, initial);
        let body = initial_post.body.clone().unwrap_or_default();
        let body_truncated = initial_post.body_truncated;
        let subsequent_events = ticket
            .events
            .iter()
            .filter(|event| !event.is_initial)
            .collect::<Vec<_>>();
        let (event_range, event_page) = ticket_event_page(request, subsequent_events.len())?;
        let event_start = event_range.start;
        let mut events = subsequent_events[event_range]
            .iter()
            .enumerate()
            .map(|(index, event)| ticket_event_detail(event_start + index, event))
            .collect::<Vec<_>>();
        project_ticket_post_worker_keys(
            &self.store,
            &self.workspace_id,
            std::iter::once(&mut initial_post).chain(events.iter_mut()),
        )?;
        let implementation_reports = subsequent_events
            .iter()
            .enumerate()
            .filter(|(_, event)| event.kind.as_str() == "implementation_report")
            .map(|(sequence, event)| ticket_evidence_event(sequence, event))
            .collect::<Vec<_>>();
        let related_workers = project_ticket_related_workers(
            &self.store,
            &self.workspace_id,
            backend.related_workers(
                TicketIdOrSlug::Id(id.into()),
                ticket::TicketRelatedWorkersQuery::default(),
            )?,
        )?;
        let targets = ticket
            .meta
            .targets
            .iter()
            .map(|target| {
                let repository = self
                    .store
                    .get_repository_by_key(&self.workspace_id, &target.repository_key)?
                    .ok_or_else(|| Error::UnknownRepository(target.repository_key.clone()))?;
                Ok::<_, Error>(ticket::TicketTarget {
                    repository_key: repository.repository_key,
                    ref_selector: target.ref_selector.clone(),
                    access: target.access,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let write_repository_keys = ticket_write_target_repository_keys(&targets);
        let action_eligibility = TicketActionEligibility {
            // The HTTP request boundary projects owner eligibility; the authority
            // cannot infer a caller or permission from Ticket contents.
            can_set_parent: false,
        };
        let requests = self
            .merge_request_store
            .list_for_ticket(&self.workspace_id, id)
            .map_err(|error| Error::Store(error.to_string()))?;
        let merge_requests = requests
            .iter()
            .map(|request| {
                let repository_key = self
                    .store
                    .get_repository(&self.workspace_id, &request.repository_id)?
                    .map(|repository| repository.repository_key)
                    .ok_or_else(|| Error::UnknownRepository(request.repository_id.clone()))?;
                Ok(ticket_merge_request_summary(
                    self.source_commit_resolver.as_ref(),
                    id,
                    request,
                    repository_key,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let merge_request = (merge_requests.len() == 1).then(|| merge_requests[0].clone());
        let content_digest = ticket::ticket_content_digest(&ticket);
        let requirement_approved =
            ticket_requirement_approved(&requests, &merge_requests, &content_digest);
        let evidence = ticket_evidence_summary(
            &write_repository_keys,
            &merge_requests,
            requirement_approved,
        );
        let resource_key = ticket
            .meta
            .resource_key
            .clone()
            .or(self.store.resource_key(
                &self.workspace_id,
                WorkspaceResourceKind::Ticket,
                &ticket.meta.id,
            )?)
            .ok_or_else(|| Error::Store(format!("missing resource key for {}", ticket.meta.id)))?;
        let mut relations = ticket_relation_view_from_domain(ticket.relations);
        for relation in &mut relations.outgoing {
            relation.target_resource_key = self.store.resource_key(
                &self.workspace_id,
                WorkspaceResourceKind::Ticket,
                &relation.target,
            )?;
        }
        for relation in &mut relations.incoming {
            relation.source_resource_key = self.store.resource_key(
                &self.workspace_id,
                WorkspaceResourceKind::Ticket,
                &relation.source_ticket,
            )?;
        }
        for blocker in &mut relations.blockers {
            blocker.blocking_resource_key = self.store.resource_key(
                &self.workspace_id,
                WorkspaceResourceKind::Ticket,
                &blocker.blocking_ticket,
            )?;
        }
        let parent_link = self
            .ticket_backend
            .get_ticket_parent(ticket.meta.id.clone().into())?;
        Ok(TicketDetail {
            migration_origin: self.ticket_migration_origin(id)?,
            parent_link,
            initial_post,
            created_by: ticket.meta.created_by,
            id: ticket.meta.id,
            resource_key,
            title: ticket.meta.title,
            state: ticket.meta.workflow_state.into(),
            readiness: ticket.meta.readiness,
            priority: ticket.meta.priority,
            created_at: ticket.meta.created_at,
            updated_at: ticket.meta.updated_at,
            content_digest,
            closure_operation_key: ticket.closure_operation_key.clone(),
            current_closure: ticket.current_closure.clone(),
            closure_history: ticket.case_history.clone(),
            legacy_handoff: ticket.legacy_workflow_snapshot.clone(),
            queued_by: ticket.meta.queued_by,
            queued_at: ticket.meta.queued_at,
            targets,
            risk_flags: ticket.meta.risk_flags,
            tags: ticket.tags,
            body,
            body_truncated,
            event_count: subsequent_events.len(),
            events,
            event_page,
            artifact_count: ticket.artifacts.len(),
            artifacts: ticket
                .artifacts
                .into_iter()
                .map(|artifact| artifact.relative_path.display().to_string())
                .collect(),
            relations,
            implementation_reports,
            related_workers,
            action_eligibility,
            merge_requests,
            merge_request,
            evidence,
            resolution: ticket
                .resolution
                .map(|resolution| resolution.as_str().to_string()),
            record_source: "sqlite_yoi_ticket".to_string(),
        })
    }
}

impl SqliteWorkspaceAuthority {
    /// Bounded list projection: read only one immutable closure record and the
    /// migration handoff, never the full body or event history for every row.
    fn populate_ticket_summary_case_fields(&self, summary: &mut TicketSummary) -> Result<()> {
        self.store.with_conn(|conn| {
            summary.closure_operation_key = conn.query_row(
                "SELECT closure_operation_key FROM typed_ticket_case_metadata WHERE workspace_id=?1 AND ticket_id=?2",
                params![self.workspace_id, summary.id], |row| row.get(0)
            ).optional()?.flatten();
            if summary.state == server_api::BrowserTicketState::Closed {
                if let Some(key) = &summary.closure_operation_key {
                    let json: Option<String> = conn.query_row(
                        "SELECT judgment_json FROM typed_ticket_case_history WHERE workspace_id=?1 AND ticket_id=?2 AND operation_key=?3",
                        params![self.workspace_id, summary.id, key], |row| row.get(0)
                    ).optional()?;
                    if let Some(json) = json {
                        let entry: ticket::TicketCaseHistoryEntry = serde_json::from_str(&json).map_err(|e| Error::Store(e.to_string()))?;
                        let reason = match entry.action {
                            ticket::TicketCaseAction::Close { reason } | ticket::TicketCaseAction::CorrectClosure { reason } => reason,
                            ticket::TicketCaseAction::Reopen => return Err(Error::Store("Closure key names a reopen receipt".into())),
                        };
                        summary.current_closure = Some(ticket::TicketClosureJudgment {
                            operation_key: entry.operation_key, reason, explanation: entry.explanation,
                            references: entry.references, author: entry.author, at: entry.at,
                        });
                    }
                }
            }
            let snapshot: Option<String> = conn.query_row(
                "SELECT snapshot_json FROM typed_ticket_legacy_workflow_snapshot WHERE workspace_id=?1 AND ticket_id=?2",
                params![self.workspace_id, summary.id], |row| row.get(0)
            ).optional()?;
            summary.legacy_handoff = snapshot.map(|json| serde_json::from_str(&json).map_err(|e| Error::Store(e.to_string()))).transpose()?;
            Ok(())
        })
    }
}

impl TicketAuthority for SqliteWorkspaceAuthority {
    fn list_tickets(&self, limit: usize) -> Result<ProjectRecordList<TicketSummary>> {
        let projection = self.ticket_backend.list_workspace_projection(limit)?;
        let items = projection
            .items
            .into_iter()
            .map(|item| {
                let mut summary = ticket_summary_from_sqlite_item(item)?;
                self.populate_ticket_summary_case_fields(&mut summary)?;
                Ok(summary)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(ProjectRecordList {
            items,
            invalid_records: Vec::new(),
            record_authority: "workspace-sqlite".to_string(),
        })
    }

    fn list_ticket_page(&self, request: TicketListProjectionRequest) -> Result<TicketSummaryPage> {
        let limit = request.limit.unwrap_or(30).clamp(1, 100);
        let mut states = request.states;
        states.sort();
        states.dedup();
        let parsed_states = states
            .iter()
            .map(|state| {
                TicketState::parse(state).ok_or_else(|| {
                    Error::InvalidRecordId(format!("unsupported ticket state `{state}`"))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let fingerprint = format!(
            "ticket-summary:v2:sort=priority:states={}",
            states.join(",")
        );
        let after = request
            .cursor
            .as_deref()
            .map(|cursor| parse_ticket_summary_cursor(cursor, &fingerprint))
            .transpose()?;
        let page =
            self.ticket_backend
                .list_workspace_projection_page(SqliteTicketListPageQuery {
                    states: parsed_states,
                    limit,
                    after,
                })?;
        let items = page
            .items
            .into_iter()
            .map(|item| {
                let mut summary = ticket_summary_from_sqlite_item(item)?;
                self.populate_ticket_summary_case_fields(&mut summary)?;
                Ok(summary)
            })
            .collect::<Result<Vec<_>>>()?;
        let next_cursor = page
            .next
            .map(|position| make_ticket_summary_cursor(&fingerprint, position));
        Ok(TicketSummaryPage {
            page: QueryPage {
                limit,
                returned: items.len(),
                has_more: page.has_more,
                next_cursor,
                sort: "priority".to_string(),
                source_limit: None,
                source_truncated: false,
            },
            items,
            invalid_records: Vec::new(),
            record_authority: RECORD_SOURCE_WORKSPACE_SQLITE.to_string(),
        })
    }

    fn query_tickets(&self, mut query: TicketQueryRequest) -> Result<TicketQueryResponse> {
        self.normalize_parent_filter(&mut query.parent)?;
        let mut page = TicketQueryPage::new(&query, None)?;
        let candidates = self.query_ticket_candidates(&query, &page)?;
        page.source_truncated = candidates.len() > page.source_limit();
        for candidate in candidates.into_iter().take(page.source_limit()) {
            let authoritative = self
                .ticket_backend
                .show(TicketIdOrSlug::Id(candidate.id.clone()))?;
            let body = authoritative.document.body.clone();
            let events = authoritative.events.clone();
            let detail = self.ticket_detail_from_ticket(
                authoritative,
                TicketShowRequest::default(),
                &self.ticket_backend,
            )?;
            page.scan(candidate, &query, &detail, body.as_str(), &events);
        }
        Ok(page.finish(RECORD_SOURCE_WORKSPACE_SQLITE))
    }

    fn ticket(&self, id: &str) -> Result<TicketDetail> {
        self.read_ticket_detail(id, TicketShowRequest::default())
    }

    fn show_ticket(&self, id: &str, query: TicketShowRequest) -> Result<TicketDetail> {
        self.read_ticket_detail(id, query)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum TicketQuerySort {
    Relevance,
    UpdatedDesc,
    CreatedDesc,
    Priority,
    Title,
}

impl std::fmt::Display for TicketQuerySort {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Relevance => "relevance",
            Self::UpdatedDesc => "updated_desc",
            Self::CreatedDesc => "created_desc",
            Self::Priority => "priority",
            Self::Title => "title",
        })
    }
}

/// Cursor position in the SQL candidate order, before evidence filters.
pub(crate) struct TicketQueryCandidate {
    pub(crate) id: String,
    key: String,
}

impl TicketQueryCandidate {
    pub(crate) fn new(sort: TicketQuerySort, id: String, key: String, rank: i64) -> Self {
        let key = match sort {
            TicketQuerySort::Priority | TicketQuerySort::Relevance => format!("{rank}|{key}"),
            _ => key,
        };
        Self { id, key }
    }
}

pub(crate) struct TicketQueryPage {
    pub(crate) sort: TicketQuerySort,
    limit: usize,
    fingerprint: String,
    after: Option<(String, String)>,
    pub(crate) source_truncated: bool,
    last_scanned: Option<TicketQueryCandidate>,
    items: Vec<TicketQueryItem>,
    last_returned: Option<String>,
    matches_truncated: bool,
}

impl TicketQueryPage {
    pub(crate) fn new(query: &TicketQueryRequest, workspace: Option<&str>) -> Result<Self> {
        validate_ticket_query(query)?;
        let limit = query.limit.unwrap_or(50).clamp(1, 100);
        let sort = normalize_ticket_sort(query.sort.as_deref(), query.query.is_some())?;
        let mut fingerprint = ticket_query_fingerprint(query, sort);
        if let Some(workspace) = workspace {
            fingerprint = format!("postgres:{workspace}\n{fingerprint}");
        }
        let after = query
            .cursor
            .as_deref()
            .map(|cursor| parse_bound_query_cursor(cursor, &fingerprint))
            .transpose()?;
        Ok(Self {
            sort,
            limit,
            fingerprint,
            after,
            source_truncated: false,
            items: Vec::new(),
            last_scanned: None,
            last_returned: None,
            matches_truncated: false,
        })
    }

    pub(crate) fn source_limit(&self) -> usize {
        self.limit + 1
    }

    fn cursor(&self, candidate: &TicketQueryCandidate) -> String {
        make_bound_query_cursor(&self.fingerprint, &candidate.key, &candidate.id)
    }

    pub(crate) fn scan(
        &mut self,
        candidate: TicketQueryCandidate,
        query: &TicketQueryRequest,
        detail: &TicketDetail,
        body: &str,
        events: &[TicketEvent],
    ) {
        if ticket_matches_query(detail, body, events, query) {
            if self.items.len() == self.limit {
                self.matches_truncated = true;
            } else {
                self.last_returned = Some(self.cursor(&candidate));
                self.items
                    .push(ticket_query_item(detail, body, events, query));
            }
        }
        self.last_scanned = Some(candidate);
    }

    pub(crate) fn finish(self, record_authority: &str) -> TicketQueryResponse {
        // A bounded scan can contain no matches. Resume after the last scanned
        // candidate unless the output limit left a match from this scan unread.
        let next_cursor = if self.matches_truncated {
            self.last_returned.clone()
        } else if self.source_truncated {
            self.last_scanned
                .as_ref()
                .map(|candidate| self.cursor(candidate))
        } else {
            None
        };
        TicketQueryResponse {
            page: QueryPage {
                limit: self.limit,
                returned: self.items.len(),
                has_more: next_cursor.is_some(),
                next_cursor,
                sort: self.sort.to_string(),
                source_limit: Some(self.source_limit()),
                source_truncated: self.source_truncated,
            },
            items: self.items,
            record_authority: record_authority.to_owned(),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum TicketQueryDialect {
    Sqlite,
    Postgres { worker_limit: i64 },
}

pub(crate) enum TicketQueryParam {
    Text(String),
    Integer(i64),
}

impl TicketQueryDialect {
    fn is_false(self, column: &str) -> String {
        match self {
            Self::Sqlite => format!("{column}=0"),
            Self::Postgres { .. } => format!("NOT {column}"),
        }
    }

    fn closure_reason(self) -> &'static str {
        match self {
            Self::Sqlite => "json_extract(h.judgment_json,'$.action.reason')",
            Self::Postgres { .. } => "(h.judgment_json::jsonb #> '{action,reason}')",
        }
    }

    fn json_parameter(self, parameter: &str) -> String {
        match self {
            Self::Sqlite => format!("json_extract({parameter},'$')"),
            Self::Postgres { .. } => format!("({parameter}::text::jsonb)"),
        }
    }

    fn closure_reason_text(self) -> &'static str {
        match self {
            Self::Sqlite => {
                "COALESCE('other ' || json_extract(h.judgment_json,'$.action.reason.other'), json_extract(h.judgment_json,'$.action.reason'))"
            }
            Self::Postgres { .. } => {
                "COALESCE('other ' || (h.judgment_json::jsonb #>> '{action,reason,other}'), h.judgment_json::jsonb #>> '{action,reason}')"
            }
        }
    }

    fn binary(self, expression: &str) -> String {
        match self {
            Self::Sqlite => expression.into(),
            Self::Postgres { .. } => format!("({expression}) COLLATE \"C\""),
        }
    }

    fn lowercase(self, expression: &str) -> String {
        match self {
            Self::Sqlite => format!("ticket_query_lower({expression})"),
            // Root Unicode lowercasing, followed by byte-order comparison of
            // the result, independent of the database's default locale.
            Self::Postgres { .. } => {
                format!("lower(({expression}) COLLATE pg_catalog.\"unicode\")")
            }
        }
    }

    fn contains(self, expression: &str, needle: &str) -> String {
        let lower = self.lowercase(expression);
        match self {
            Self::Sqlite => format!("instr({lower},{needle})>0"),
            Self::Postgres { .. } => format!("strpos({},{needle})>0", self.binary(&lower)),
        }
    }
}

impl TicketQuerySort {
    pub(crate) fn candidate_order(self) -> &'static str {
        match self {
            Self::Title => "sort_key ASC, ticket_id ASC",
            Self::CreatedDesc | Self::UpdatedDesc => "sort_key DESC, ticket_id ASC",
            Self::Priority | Self::Relevance => "sort_rank ASC, sort_key DESC, ticket_id ASC",
        }
    }
}

pub(crate) fn ticket_query_candidate_sql(
    workspace: &str,
    query: &TicketQueryRequest,
    page: &TicketQueryPage,
    dialect: TicketQueryDialect,
) -> Result<(String, Vec<TicketQueryParam>)> {
    use TicketQueryParam::{Integer, Text};
    let mut values = vec![Text(workspace.into())];
    let marker = match dialect {
        TicketQueryDialect::Sqlite => '?',
        TicketQueryDialect::Postgres { worker_limit } => {
            // $2 caps hydration; $3 is reserved by the shared detail SQL.
            values.extend([Integer(page.source_limit() as i64), Integer(worker_limit)]);
            '$'
        }
    };
    let mut bind = |value| {
        values.push(value);
        format!("{marker}{}", values.len())
    };
    let mut predicates = vec![format!("t.workspace_id={marker}1")];
    let reason_expr = dialect.closure_reason();
    let active_tag = dialect.is_false("tag.deleted");
    let active_kind = dialect.is_false("event.archived");
    let updated = dialect.binary("COALESCE(t.updated_at,'')");
    if let Some(parent) = &query.parent {
        match parent {
            ticket::TicketParentFilter::None {} => predicates.push("NOT EXISTS (SELECT 1 FROM typed_ticket_parent_links p WHERE p.workspace_id=t.workspace_id AND p.ticket_id=t.ticket_id AND p.parent_ticket_id IS NOT NULL)".into()),
            ticket::TicketParentFilter::Parent { ticket } => {
                let parent = bind(Text(ticket.clone()));
                predicates.push(format!("EXISTS (SELECT 1 FROM typed_ticket_parent_links p WHERE p.workspace_id=t.workspace_id AND p.ticket_id=t.ticket_id AND p.parent_ticket_id={parent})"));
            }
        }
    }
    if !query.states.is_empty() {
        let states = query
            .states
            .iter()
            .map(|state| bind(Text(state.as_str().into())))
            .collect::<Vec<_>>();
        predicates.push(format!("t.workflow_state IN ({})", states.join(",")));
    }
    if let Some(reason) = &query.closure_reason {
        let encoded =
            serde_json::to_string(reason).map_err(|e| Error::InvalidInput(e.to_string()))?;
        let value = dialect.json_parameter(&bind(Text(encoded)));
        predicates.push(format!("t.workflow_state='closed' AND EXISTS (SELECT 1 FROM typed_ticket_case_metadata m JOIN typed_ticket_case_history h ON h.workspace_id=m.workspace_id AND h.ticket_id=m.ticket_id AND h.operation_key=m.closure_operation_key WHERE m.workspace_id=t.workspace_id AND m.ticket_id=t.ticket_id AND {reason_expr}={value})"));
    }
    for id in &query.tag_ids {
        let id = bind(Text(id.clone()));
        predicates.push(format!("EXISTS (SELECT 1 FROM typed_ticket_tags l JOIN workspace_tags tag ON tag.workspace_id=l.workspace_id AND tag.tag_id=l.tag_id WHERE l.workspace_id=t.workspace_id AND l.ticket_id=t.ticket_id AND l.tag_id={id} AND {active_tag})"));
    }
    for (ids, negate) in [(&query.tag_ids_any, false), (&query.tag_ids_none, true)] {
        if !ids.is_empty() {
            let ids = ids
                .iter()
                .map(|id| bind(Text(id.clone())))
                .collect::<Vec<_>>()
                .join(",");
            let not = if negate { "NOT " } else { "" };
            predicates.push(format!("{not}EXISTS (SELECT 1 FROM typed_ticket_tags l JOIN workspace_tags tag ON tag.workspace_id=l.workspace_id AND tag.tag_id=l.tag_id WHERE l.workspace_id=t.workspace_id AND l.ticket_id=t.ticket_id AND l.tag_id IN ({ids}) AND {active_tag})"));
        }
    }
    let text_rank = if matches!(dialect, TicketQueryDialect::Postgres { .. })
        && query
            .query
            .as_deref()
            .is_some_and(|text| text.contains('\0'))
    {
        // No PostgreSQL text can contain NUL. Use an impossible predicate
        // instead of binding the literal or skipping the catalog query.
        predicates.push("FALSE".into());
        "3".into() // no candidate can be ranked
    } else if let Some(text) = query.query.as_ref().filter(|text| !text.is_empty()) {
        let needle = bind(Text(text.to_lowercase()));
        let title = dialect.contains("t.title", &needle);
        let body = dialect.contains("e.body", &needle);
        let active = dialect.is_false("e.archived");
        let initial = format!(
            "EXISTS (SELECT 1 FROM typed_ticket_events e WHERE e.workspace_id=t.workspace_id AND e.ticket_id=t.ticket_id AND e.event_index=-1 AND {active} AND {body})"
        );
        let event = format!(
            "EXISTS (SELECT 1 FROM typed_ticket_events e WHERE e.workspace_id=t.workspace_id AND e.ticket_id=t.ticket_id AND e.event_index>=0 AND {active} AND {body})"
        );
        let reason_text = dialect.contains(dialect.closure_reason_text(), &needle);
        predicates.push(format!("({title} OR {initial} OR {event} OR EXISTS (SELECT 1 FROM typed_ticket_case_history h WHERE h.workspace_id=t.workspace_id AND h.ticket_id=t.ticket_id AND {reason_text}))"));
        format!("CASE WHEN {title} THEN 0 WHEN {initial} THEN 1 WHEN {event} THEN 2 ELSE 3 END")
    } else if query.query.is_some() {
        "0".into() // the empty literal matches every title
    } else {
        "3".into()
    };
    if let Some(value) = &query.updated_after {
        let value = bind(Text(value.clone()));
        predicates.push(format!("{updated}>{value}"));
    }
    if let Some(value) = &query.updated_before {
        let value = bind(Text(value.clone()));
        predicates.push(format!("{updated}<{value}"));
    }
    if query.related_ticket_id.is_some() || query.relation_kind.is_some() {
        let related = query
            .related_ticket_id
            .as_ref()
            .map(|value| bind(Text(value.clone())));
        let kind = query
            .relation_kind
            .as_ref()
            .map(|value| bind(Text(value.clone())));
        let related = related
            .map(|value| format!("AND ((r.ticket_id=t.ticket_id AND r.target={value}) OR (r.target=t.ticket_id AND r.ticket_id={value}))"))
            .unwrap_or_else(|| {
                "AND (r.ticket_id=t.ticket_id OR r.target=t.ticket_id)".to_string()
            });
        let kind = kind
            .map(|value| format!("AND r.kind={value}"))
            .unwrap_or_default();
        predicates.push(format!("EXISTS (SELECT 1 FROM typed_ticket_relations r WHERE r.workspace_id=t.workspace_id {related} {kind})"));
    }
    let blocker = "EXISTS (SELECT 1 FROM typed_ticket_relations relation
        JOIN typed_tickets blocker ON blocker.workspace_id=relation.workspace_id
         AND blocker.ticket_id=CASE WHEN relation.ticket_id=t.ticket_id THEN relation.target ELSE relation.ticket_id END
        WHERE relation.workspace_id=t.workspace_id
          AND ((relation.ticket_id=t.ticket_id AND relation.kind='depends_on')
            OR (relation.target=t.ticket_id AND relation.kind='blocks'))
          AND blocker.workflow_state = 'open')";
    if !query.event_kinds.is_empty() {
        let event_kinds = query
            .event_kinds
            .iter()
            .map(|kind| bind(Text(kind.clone())))
            .collect::<Vec<_>>();
        predicates.push(format!("EXISTS (SELECT 1 FROM typed_ticket_events event WHERE event.workspace_id=t.workspace_id AND event.ticket_id=t.ticket_id AND event.event_index >= 0 AND {active_kind} AND event.kind IN ({}))", event_kinds.join(",")));
    }
    // SQL only narrows immutable Ticket metadata. Review/evidence filters
    // must use the same provider + complete linked-result projection as ShowTicket;
    // a primary-MR/latest-request or implementation-report heuristic loses candidates.
    for attention in &query.attention {
        match attention.as_str() {
            "blocked" => predicates.push(blocker.into()),
            "unblocked" => predicates.push(format!("NOT {blocker}")),
            _ => {} // live evidence is evaluated after observation
        }
    }

    let key = match page.sort {
        TicketQuerySort::Title => dialect.binary(&dialect.lowercase("t.title")),
        TicketQuerySort::CreatedDesc => dialect.binary("COALESCE(t.created_at,'')"),
        _ => updated,
    };
    let id = dialect.binary("t.ticket_id");
    let rank = match page.sort {
        TicketQuerySort::Relevance => text_rank,
        // Today all cases project to background, independently of workflow state.
        TicketQuerySort::Priority => "2".into(),
        _ => "0".into(),
    };
    if let Some((cursor_key, cursor_id)) = &page.after {
        let (cursor_rank, cursor_key) = match page.sort {
            TicketQuerySort::Priority | TicketQuerySort::Relevance => {
                let (rank, key) = cursor_key.split_once('|').unwrap_or(("9", ""));
                (Some(rank.parse::<i64>().unwrap_or(9)), key)
            }
            _ => (None, cursor_key.as_str()),
        };
        let cursor_key = bind(Text(cursor_key.into()));
        let cursor_id = bind(Text(cursor_id.clone()));
        let op = if matches!(page.sort, TicketQuerySort::Title) {
            ">"
        } else {
            "<"
        };
        let tail = format!("({key}{op}{cursor_key} OR ({key}={cursor_key} AND {id}>{cursor_id}))");
        predicates.push(if let Some(rank_after) = cursor_rank {
            let rank_after = bind(Integer(rank_after));
            format!("({rank}>CAST({rank_after} AS BIGINT) OR ({rank}=CAST({rank_after} AS BIGINT) AND {tail}))")
        } else {
            tail
        });
    }
    let limit = bind(Integer((page.source_limit() + 1) as i64));
    let order = page.sort.candidate_order();
    let sql = format!(
        "SELECT {id} AS ticket_id, {key} AS sort_key, CAST({rank} AS BIGINT) AS sort_rank
        FROM typed_tickets t WHERE {} ORDER BY {order} LIMIT {limit}",
        predicates.join(" AND ")
    );
    Ok((sql, values))
}

fn ticket_event_ref(sequence: usize, event: &TicketEvent) -> String {
    if !event.event_ref.is_empty() {
        return event.event_ref.clone();
    }
    event
        .attributes
        .get("event_id")
        .cloned()
        .unwrap_or_else(|| format!("sequence:{sequence}"))
}

pub(crate) fn ticket_post_body_digest(body: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(body.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) fn ticket_event_page(
    request: TicketShowRequest,
    count: usize,
) -> Result<(std::ops::Range<usize>, QueryPage)> {
    let limit = request
        .event_limit
        .unwrap_or(TICKET_EVENT_LIMIT)
        .clamp(1, TICKET_EVENT_LIMIT);
    let end = request
        .event_cursor
        .as_deref()
        .map(|cursor| parse_offset_cursor(cursor, "event_cursor"))
        .transpose()?
        .unwrap_or(count)
        .min(count);
    let start = end.saturating_sub(limit);
    Ok((
        start..end,
        QueryPage {
            limit,
            returned: end - start,
            has_more: start > 0,
            next_cursor: (start > 0).then(|| start.to_string()),
            sort: "sequence_desc".into(),
            source_limit: None,
            source_truncated: false,
        },
    ))
}

pub(crate) fn ticket_merge_request_summary(
    resolver: &dyn TicketSourceCommitResolver,
    ticket_id: &str,
    request: &MergeRequest,
    repository_key: String,
) -> TicketMergeRequestSummary {
    // Completed evidence is anchored to the saved merge, not its former branch.
    let observation = if request.state.is_open() {
        request.selector_from.as_deref().map_or_else(
            || {
                Err(server_api::MergeRequestRefDiagnostic {
                    code: "source_ref_selector_missing".into(),
                    message: "Open Merge Request has no source selector".into(),
                })
            },
            |selector| {
                resolver.resolve_source_commit(
                    ticket_id,
                    &request.merge_request_id,
                    &request.repository_id,
                    selector,
                )
            },
        )
    } else {
        Err(server_api::MergeRequestRefDiagnostic {
            code: "not_required".into(),
            message: String::new(),
        })
    };
    merge_request_summary(request.clone(), repository_key, observation)
}

pub(crate) fn ticket_event_detail(sequence: usize, event: &TicketEvent) -> TicketEventDetail {
    let (body, body_truncated) = truncate_body(
        event.body.as_str(),
        if event.is_initial {
            DETAIL_BODY_LIMIT
        } else {
            TICKET_EVENT_BODY_LIMIT
        },
    );
    let mut attributes = event.attributes.clone();
    // Keep immutable send input out of the ordinary rendered-post projection.
    // Delivery uses that input, never the mutable current post body.
    attributes.remove("conversation_comment_input");
    if ticket::ticket_comment_author(event).is_some() {
        attributes.insert(
            "mentions".into(),
            serde_json::to_string(&ticket::ticket_comment_mentions(event))
                .unwrap_or_else(|_| "[]".into()),
        );
        if let Some(reply_to) = ticket::ticket_comment_reply_to(event) {
            attributes.insert("reply_to".into(), reply_to.to_owned());
        }
    }
    TicketEventDetail {
        is_initial: event.is_initial,
        edited_at: event.edited_at.clone(),
        edited_by: event.edited_by.clone(),
        author_worker_key: None,
        edited_by_worker_key: None,
        // Eligibility needs the authenticated viewer; a comment kind is not authority.
        editable: false,
        body_digest: ticket_post_body_digest(event.body.as_str()),
        body_truncated,
        sequence,
        event_ref: ticket_event_ref(sequence, event),
        kind: event.kind.as_str().to_owned(),
        author: event.author.clone(),
        at: event.at.clone(),
        status: event.status.clone(),
        from: event.from.clone(),
        to: event.to.clone(),
        reason: event.reason.clone(),
        state_field: event.state_field.clone(),
        heading: event.heading.clone(),
        body: Some(body),
        attributes,
        references: event
            .references
            .iter()
            .map(|reference| format!("{}:{}", reference.kind.as_str(), reference.target))
            .collect(),
    }
}

pub(crate) fn ticket_evidence_event(sequence: usize, event: &TicketEvent) -> TicketEvidenceEvent {
    TicketEvidenceEvent {
        event_ref: ticket_event_ref(sequence, event),
        sequence,
        kind: event.kind.as_str().to_owned(),
        at: event.at.clone(),
        author: event.author.clone(),
        excerpt: truncate_body(event.body.as_str(), 512).0,
    }
}

pub(crate) fn merge_request_summary(
    request: MergeRequest,
    repository_key: String,
    source_observation: std::result::Result<String, server_api::MergeRequestRefDiagnostic>,
) -> TicketMergeRequestSummary {
    let (current_subject_ref, source_ref_observation, integration_evidence_error) =
        if request.state.is_completed() {
            (
                request
                    .merged_result()
                    .ok()
                    .map(|merge| merge.approved_source_ref.clone()),
                server_api::TicketSourceRefObservation::NotRequired {},
                request
                    .integration_approval()
                    .err()
                    .map(|error| error.code().to_string()),
            )
        } else if request.state.is_canceled() {
            (
                None,
                server_api::TicketSourceRefObservation::NotRequired {},
                None,
            )
        } else {
            match source_observation {
                Ok(subject) => (
                    Some(subject),
                    server_api::TicketSourceRefObservation::Observed {},
                    None,
                ),
                Err(error) => (
                    None,
                    server_api::TicketSourceRefObservation::Unavailable { code: error.code },
                    None,
                ),
            }
        };
    let latest_review_request = request.thread.iter().rev().find_map(|event| match event {
        MergeRequestThreadEvent::ReviewRequested(review) => Some(review),
        _ => None,
    });
    let current_review = if request.state.is_completed() {
        request.integration_approval().ok()
    } else {
        current_subject_ref
            .as_deref()
            .and_then(|subject_ref| request.effective_review(subject_ref))
    };
    let current_review_request = current_review
        .and_then(|review| {
            request.thread.iter().find_map(|event| match event {
                MergeRequestThreadEvent::ReviewRequested(review_request)
                    if review_request.event_id == review.request_event_id =>
                {
                    Some(review_request)
                }
                _ => None,
            })
        })
        .or_else(|| {
            current_subject_ref.as_deref().and_then(|subject_ref| {
                request.thread.iter().rev().find_map(|event| match event {
                    MergeRequestThreadEvent::ReviewRequested(review)
                        if review.subject_ref == subject_ref =>
                    {
                        Some(review)
                    }
                    _ => None,
                })
            })
        });
    let review_status = if integration_evidence_error.is_some()
        || matches!(
            source_ref_observation,
            server_api::TicketSourceRefObservation::Unavailable { .. }
        ) {
        "unknown"
    } else {
        match current_review.map(|review| &review.decision) {
            Some(ReviewDecision::Approve) => "approved",
            Some(ReviewDecision::RequestChanges) => "changes_requested",
            None if latest_review_request.is_some() => "pending",
            None => "none",
        }
    }
    .to_string();
    let state = request.state.clone().into();

    TicketMergeRequestSummary {
        merge_request_id: request.merge_request_id.clone(),
        repository_key,
        state,
        review_status,
        selector_from: request.selector_from.clone(),
        selector_to: request.selector_to.clone(),
        updated_at: request.updated_at.to_rfc3339(),
        current_subject_ref,
        source_ref_observation,
        integration_evidence_error,
        review_subject_ref: current_review_request
            .or(latest_review_request)
            .map(|review| review.subject_ref.clone()),
        review_requested_at: current_review_request.map(|review| review.created_at.to_rfc3339()),
        review_submitted_at: current_review.map(|review| review.created_at.to_rfc3339()),
        review_excerpt: current_review.map(|review| truncate_body(&review.body, 240).0),
    }
}

fn substantive_item_edit(event: &TicketEvent) -> bool {
    // Initial-comment edits replace requirements without appending an item_edit event.
    // Discussion-comment edits do not change the Ticket's requirement scope.
    if event.is_initial && event.edited_at.is_some() {
        return true;
    }
    if event.kind.as_str() != "item_edit" {
        return false;
    }
    let Some(changes) = event.attributes.get("changes") else {
        // Legacy item-edit events do not identify changed fields. Treat them as
        // substantive so readiness fails closed rather than accepting a stale review.
        return true;
    };
    changes
        .split(',')
        .map(str::trim)
        .any(|field| matches!(field, "title" | "body" | "target" | "targets"))
}

pub(crate) fn ticket_write_target_repository_keys(targets: &[ticket::TicketTarget]) -> Vec<&str> {
    targets
        .iter()
        .filter(|target| target.access == ticket::TicketTargetAccess::ReadWrite)
        .map(|target| target.repository_key.as_str())
        .collect()
}

pub(crate) fn ticket_requirement_approved(
    requests: &[MergeRequest],
    summaries: &[TicketMergeRequestSummary],
    content_digest: &str,
) -> bool {
    let subjects = summaries
        .iter()
        .filter(|request| {
            !matches!(
                request.state,
                server_api::MergeRequestState::Canceled { .. }
            )
        })
        .map(|request| {
            request.current_subject_ref.as_ref().map(|subject_ref| {
                merge_request::MergeRequestReviewSubject {
                    merge_request_id: request.merge_request_id.clone(),
                    subject_ref: subject_ref.clone(),
                }
            })
        })
        .collect::<Option<Vec<_>>>();
    subjects.is_some_and(|subjects| {
        merge_request::requirement_approval(requests, content_digest, &subjects, None).is_ok()
    })
}

pub(crate) fn ticket_evidence_summary(
    _ticket_write_repository_keys: &[&str],
    merge_requests: &[TicketMergeRequestSummary],
    requirement_approved: bool,
) -> TicketEvidenceSummary {
    let relevant = merge_requests
        .iter()
        .filter(|request| {
            !matches!(
                request.state,
                server_api::MergeRequestState::Canceled { .. }
            )
        })
        .collect::<Vec<_>>();
    let has_merge_request = !relevant.is_empty();
    let has_current_subject_ref = has_merge_request
        && relevant.iter().all(|request| {
            request
                .current_subject_ref
                .as_deref()
                .is_some_and(|subject| !subject.is_empty())
        });
    let has_review_request = has_merge_request
        && relevant
            .iter()
            .all(|request| request.review_subject_ref.is_some());
    let has_commit = has_current_subject_ref;
    let unresolved_request_changes = relevant
        .iter()
        .any(|request| request.review_status == "changes_requested");
    let approved_current_subject = has_merge_request
        && relevant.iter().all(|request| {
            request.review_status == "approved" && request.integration_evidence_error.is_none()
        });
    let observation_unavailable = relevant.iter().any(|request| {
        matches!(
            request.source_ref_observation,
            server_api::TicketSourceRefObservation::Unavailable { .. }
        )
    });
    // Evaluated on every Ticket detail/query: approval must bind the current Ticket
    // content digest and every relevant MR source/result commit. Later timestamps
    // or last-arriving approvals cannot attest to different content.
    let review_after_rescope = approved_current_subject && requirement_approved;
    let review_status = if !has_merge_request {
        None
    } else if observation_unavailable
        || relevant
            .iter()
            .any(|request| request.integration_evidence_error.is_some())
    {
        Some("unknown".into())
    } else if unresolved_request_changes {
        Some("changes_requested".into())
    } else if review_after_rescope {
        Some("approved".into())
    } else {
        Some("pending".into())
    };
    let mut missing = Vec::new();
    if observation_unavailable {
        missing.push("source_ref_unavailable".into());
    }
    if relevant
        .iter()
        .any(|request| request.integration_evidence_error.is_some())
    {
        missing.push("integration_evidence".into());
    }
    if has_merge_request && !has_current_subject_ref {
        missing.push("current_subject_ref".into());
    }
    if has_merge_request && !has_commit {
        missing.push("commit".into());
    }
    if unresolved_request_changes {
        missing.push("unresolved_request_changes".into());
    }
    if has_merge_request && !approved_current_subject {
        missing.push("approved_current_subject".into());
    }
    if approved_current_subject && !requirement_approved {
        missing.push("review_after_rescope".into());
    }
    TicketEvidenceSummary {
        has_merge_request,
        has_current_subject_ref,
        has_review_request,
        has_commit,
        review_status,
        approved_current_subject,
        review_after_rescope,
        unresolved_request_changes,
        complete_for_integration: has_merge_request && missing.is_empty(),
        missing,
    }
}

fn validate_ticket_query(query: &TicketQueryRequest) -> Result<()> {
    if let Some(ticket::TicketClosureReason::Other(text)) = &query.closure_reason
        && (text.trim().is_empty() || text.len() > 1024 || text.contains('\0'))
    {
        return Err(Error::InvalidInput(
            "Closure reason Other must be nonblank and at most 1024 bytes without NUL".into(),
        ));
    }
    for ids in [&query.tag_ids, &query.tag_ids_any, &query.tag_ids_none] {
        if ids.len() > 100 || ids.iter().any(|id| id.is_empty() || id.len() > 128) {
            return Err(Error::InvalidInput(
                "tag filters require at most 100 nonempty stable IDs of at most 128 bytes".into(),
            ));
        }
    }
    for evidence in &query.evidence {
        if !matches!(
            evidence.as_str(),
            "merge_request" | "commit" | "approved_review"
        ) {
            return Err(Error::InvalidRecordId(format!(
                "unsupported Ticket evidence filter `{evidence}`"
            )));
        }
    }
    if let Some(status) = query.review_status.as_deref()
        && !matches!(
            status,
            "none"
                | "unknown"
                | "pending"
                | "approved"
                | "request_changes"
                | "unresolved_changes"
                | "changes_requested"
        )
    {
        return Err(Error::InvalidRecordId(format!(
            "unsupported review status `{status}`"
        )));
    }
    if let Some(kind) = query.relation_kind.as_deref()
        && !matches!(
            kind,
            "depends_on" | "blocks" | "related" | "supersedes" | "duplicate_of"
        )
    {
        return Err(Error::InvalidRecordId(format!(
            "unsupported Ticket relation kind `{kind}`"
        )));
    }
    validate_time_bounds(
        query.updated_after.as_deref(),
        query.updated_before.as_deref(),
    )
}

fn validate_time_bounds(after: Option<&str>, before: Option<&str>) -> Result<()> {
    let parse = |field: &str, value: &str| {
        chrono::DateTime::parse_from_rfc3339(value)
            .map_err(|_| Error::InvalidRecordId(format!("{field} must be an RFC3339 timestamp")))
    };
    if let Some(after) = after {
        parse("updated_after", after)?;
    }
    if let Some(before) = before {
        parse("updated_before", before)?;
    }
    Ok(())
}

fn normalize_ticket_sort(sort: Option<&str>, has_query: bool) -> Result<TicketQuerySort> {
    match sort.unwrap_or(if has_query {
        "relevance"
    } else {
        "updated_desc"
    }) {
        "relevance" => Ok(TicketQuerySort::Relevance),
        "updated_desc" => Ok(TicketQuerySort::UpdatedDesc),
        "created_desc" => Ok(TicketQuerySort::CreatedDesc),
        "priority" => Ok(TicketQuerySort::Priority),
        "title" => Ok(TicketQuerySort::Title),
        other => Err(Error::InvalidRecordId(format!(
            "unsupported Ticket query sort `{other}`"
        ))),
    }
}

fn parse_offset_cursor(cursor: &str, field: &str) -> Result<usize> {
    cursor
        .parse::<usize>()
        .map_err(|_| Error::InvalidRecordId(format!("invalid {field}")))
}

fn make_bound_query_cursor(fingerprint: &str, key: &str, id: &str) -> String {
    make_query_cursor(&format!("{fingerprint}\n{key}"), id)
}

fn parse_bound_query_cursor(value: &str, fingerprint: &str) -> Result<(String, String)> {
    let (key, id) = parse_query_cursor(value)?;
    let prefix = format!("{fingerprint}\n");
    let key = key.strip_prefix(&prefix).ok_or_else(|| {
        Error::InvalidRecordId("cursor does not match the current filters or sort".to_string())
    })?;
    Ok((key.to_string(), id))
}

fn ticket_query_fingerprint(query: &TicketQueryRequest, sort: TicketQuerySort) -> String {
    let mut query = query.clone();
    query.cursor = None;
    query.limit = None;
    query.sort = Some(sort.to_string());
    serde_json::to_string(&query).expect("ticket query fingerprint must serialize")
}

fn make_query_cursor(key: &str, id: &str) -> String {
    format!("v1:{}:{key}{id}", key.len())
}

fn parse_query_cursor(cursor: &str) -> Result<(String, String)> {
    let rest = cursor
        .strip_prefix("v1:")
        .ok_or_else(|| Error::InvalidRecordId("invalid query cursor".to_string()))?;
    let (length, value) = rest
        .split_once(':')
        .ok_or_else(|| Error::InvalidRecordId("invalid query cursor".to_string()))?;
    let length = length
        .parse::<usize>()
        .map_err(|_| Error::InvalidRecordId("invalid query cursor".to_string()))?;
    if length > value.len() || !value.is_char_boundary(length) {
        return Err(Error::InvalidRecordId("invalid query cursor".to_string()));
    }
    Ok((value[..length].to_string(), value[length..].to_string()))
}

fn ticket_evidence_matches(evidence: &TicketEvidenceSummary, filter: &str) -> bool {
    match filter {
        "merge_request" => evidence.has_merge_request,
        "commit" => evidence.has_commit,
        "approved_review" => evidence.review_after_rescope,
        _ => false,
    }
}

fn ticket_attention_matches(
    evidence: &TicketEvidenceSummary,
    is_blocked: bool,
    authoritative_events: &[TicketEvent],
    attention: &str,
) -> bool {
    match attention {
        "unresolved_review" => evidence.unresolved_request_changes,
        "missing_commit" => !evidence.has_commit,
        "blocked" => is_blocked,
        "unblocked" => !is_blocked,
        "awaiting_review" => {
            evidence.has_review_request && evidence.review_status.as_deref() == Some("pending")
        }
        "unresolved_changes" => evidence.unresolved_request_changes,
        "stale_after_rescope" => {
            authoritative_events.iter().any(substantive_item_edit)
                && evidence
                    .missing
                    .iter()
                    .any(|reason| reason == "review_after_rescope")
        }
        "missing_evidence" => evidence.has_merge_request && !evidence.complete_for_integration,
        _ => false,
    }
}

fn closure_reason_text(action: &ticket::TicketCaseAction) -> Option<String> {
    let reason = match action {
        ticket::TicketCaseAction::Close { reason }
        | ticket::TicketCaseAction::CorrectClosure { reason } => reason,
        ticket::TicketCaseAction::Reopen => return None,
    };
    Some(match reason {
        ticket::TicketClosureReason::Completed => "completed".into(),
        ticket::TicketClosureReason::NotPlanned => "not_planned".into(),
        ticket::TicketClosureReason::Duplicate => "duplicate".into(),
        ticket::TicketClosureReason::Unknown => "unknown".into(),
        ticket::TicketClosureReason::Other(text) => format!("other {text}"),
    })
}

fn ticket_matches_query(
    detail: &TicketDetail,
    authoritative_body: &str,
    authoritative_events: &[TicketEvent],
    query: &TicketQueryRequest,
) -> bool {
    if let Some(parent) = &query.parent {
        let actual = detail.parent_link.observation.parent_ticket_id.as_deref();
        match parent {
            ticket::TicketParentFilter::None {} if actual.is_some() => return false,
            ticket::TicketParentFilter::Parent { ticket } if actual != Some(ticket.as_str()) => {
                return false;
            }
            _ => {}
        }
    }
    let has_tag = |id: &String| detail.tags.iter().any(|tag| &tag.id == id);
    if !query.tag_ids.iter().all(has_tag)
        || (!query.tag_ids_any.is_empty() && !query.tag_ids_any.iter().any(has_tag))
        || query.tag_ids_none.iter().any(has_tag)
    {
        return false;
    }
    if !query.states.is_empty()
        && !query
            .states
            .iter()
            .any(|state| server_api::BrowserTicketState::from(*state) == detail.state)
    {
        return false;
    }
    if query
        .updated_after
        .as_ref()
        .is_some_and(|after| detail.updated_at.as_deref().unwrap_or("") <= after.as_str())
        || query
            .updated_before
            .as_ref()
            .is_some_and(|before| detail.updated_at.as_deref().unwrap_or("") >= before.as_str())
    {
        return false;
    }
    if !query.event_kinds.is_empty()
        && !authoritative_events.iter().any(|event| {
            query
                .event_kinds
                .iter()
                .any(|kind| kind == event.kind.as_str())
        })
    {
        return false;
    }
    if let Some(review_status) = &query.review_status {
        let matches = match review_status.as_str() {
            "none" => matches!(
                detail.evidence.review_status.as_deref(),
                None | Some("none")
            ),
            "request_changes" | "unresolved_changes" => {
                detail.evidence.review_status.as_deref() == Some("changes_requested")
            }
            status => detail.evidence.review_status.as_deref() == Some(status),
        };
        if !matches {
            return false;
        }
    }
    if !query
        .evidence
        .iter()
        .all(|filter| ticket_evidence_matches(&detail.evidence, filter))
    {
        return false;
    }
    if !query.attention.iter().all(|attention| {
        ticket_attention_matches(
            &detail.evidence,
            !detail.relations.blockers.is_empty(),
            authoritative_events,
            attention.as_str(),
        )
    }) {
        return false;
    }
    if (query.related_ticket_id.is_some() || query.relation_kind.is_some())
        && !detail.relations.outgoing.iter().any(|relation| {
            query
                .related_ticket_id
                .as_ref()
                .is_none_or(|ticket_id| &relation.target == ticket_id)
                && query
                    .relation_kind
                    .as_ref()
                    .is_none_or(|kind| &relation.kind == kind)
        })
        && !detail.relations.incoming.iter().any(|relation| {
            query
                .related_ticket_id
                .as_ref()
                .is_none_or(|ticket_id| &relation.source_ticket == ticket_id)
                && query
                    .relation_kind
                    .as_ref()
                    .is_none_or(|kind| &relation.forward_kind == kind)
        })
        && !detail.relations.blockers.iter().any(|relation| {
            query
                .related_ticket_id
                .as_ref()
                .is_none_or(|ticket_id| &relation.blocking_ticket == ticket_id)
                && query
                    .relation_kind
                    .as_ref()
                    .is_none_or(|kind| &relation.relation_kind == kind)
        })
        && !detail.relations.notices.iter().any(|relation| {
            query
                .related_ticket_id
                .as_ref()
                .is_none_or(|ticket_id| &relation.related_ticket == ticket_id)
                && query
                    .relation_kind
                    .as_ref()
                    .is_none_or(|kind| &relation.kind == kind)
        })
    {
        return false;
    }
    query.query.as_ref().is_none_or(|text| {
        let needle = text.to_lowercase();
        detail.closure_history.iter().any(|entry| {
            closure_reason_text(&entry.action)
                .is_some_and(|reason| reason.to_lowercase().contains(&needle))
        }) || detail.title.to_lowercase().contains(&needle)
            || authoritative_body.to_lowercase().contains(&needle)
            || authoritative_events
                .iter()
                .any(|event| event.body.as_str().to_lowercase().contains(&needle))
    })
}

fn ticket_query_item(
    detail: &TicketDetail,
    authoritative_body: &str,
    authoritative_events: &[TicketEvent],
    query: &TicketQueryRequest,
) -> TicketQueryItem {
    let mut matched_fields = Vec::new();
    let mut snippet = None;
    let mut matching_event = None;
    if let Some(text) = query.query.as_ref() {
        let needle = text.to_lowercase();
        if let Some(reason) = detail
            .closure_history
            .iter()
            .filter_map(|entry| closure_reason_text(&entry.action))
            .find(|reason| reason.to_lowercase().contains(&needle))
        {
            matched_fields.push("closure_reason".into());
            snippet = Some(reason);
        }
        if detail.title.to_lowercase().contains(&needle) {
            matched_fields.push("title".to_string());
            snippet = Some(detail.title.clone());
        }
        if authoritative_body.to_lowercase().contains(&needle) {
            matched_fields.push("body".to_string());
            snippet.get_or_insert_with(|| matching_snippet(authoritative_body, text));
        }
        if let Some((sequence, event)) = authoritative_events
            .iter()
            .enumerate()
            .filter(|(_, event)| !event.is_initial)
            .find(|(_, event)| event.body.as_str().to_lowercase().contains(&needle))
        {
            matched_fields.push("event".to_string());
            let event_snippet = matching_snippet(event.body.as_str(), text);
            let mut evidence = ticket_evidence_event(sequence, event);
            evidence.excerpt = event_snippet.clone();
            matching_event = Some(evidence);
            snippet = Some(event_snippet);
        }
    }
    TicketQueryItem {
        id: detail.id.clone(),
        resource_key: detail.resource_key.clone(),
        title: detail.title.clone(),
        state: detail.state.clone(),
        readiness: detail.readiness.clone(),
        tags: detail.tags.clone(),
        priority: detail.priority.clone(),
        created_at: detail.created_at.clone(),
        updated_at: detail.updated_at.clone(),
        content_digest: detail.content_digest.clone(),
        closure_operation_key: detail.closure_operation_key.clone(),
        current_closure: detail.current_closure.clone(),
        legacy_handoff: detail.legacy_handoff.clone(),
        workspace_action_priority: workspace_action_priority_name(
            TicketWorkspaceActionPriority::Background,
        )
        .into(),
        matched_fields,
        snippet: snippet.map(|value| truncate_body(&value, 512).0),
        matching_event,
        relation_count: detail.relations.outgoing.len() + detail.relations.incoming.len(),
        blocker_count: detail.relations.blockers.len(),
        unresolved_blocker_count: detail.relations.blockers.len(),
        unresolved_review_count: usize::from(detail.evidence.unresolved_request_changes),
        evidence: detail.evidence.clone(),
        merge_requests: detail.merge_requests.clone(),
        merge_request: detail.merge_request.clone(),
    }
}

fn matching_snippet(body: &str, text: &str) -> String {
    let lower = body.to_lowercase();
    let start = lower
        .find(&text.to_lowercase())
        .unwrap_or(0)
        .saturating_sub(96);
    let start = body.floor_char_boundary(start);
    let end = body.ceil_char_boundary((start + 320).min(body.len()));
    body[start..end].to_string()
}

fn ticket_summary_from_sqlite_item(item: SqliteTicketListItem) -> Result<TicketSummary> {
    let projection = project_ticket_workspace_item(&item.summary, &item.relation_blockers, None);
    let resource_key = item
        .summary
        .resource_key
        .clone()
        .ok_or_else(|| Error::Store(format!("missing resource key for {}", item.summary.id)))?;
    Ok(TicketSummary {
        resource_key,
        id: item.summary.id,
        title: item.summary.title,
        state: item.summary.workflow_state.into(),
        priority: item.summary.priority,
        updated_at: item.summary.updated_at,
        tags: item.summary.tags,
        queued_by: item.summary.queued_by,
        queued_at: item.summary.queued_at,
        workspace_action_priority: workspace_action_priority_name(projection.priority).to_string(),
        record_source: "sqlite_yoi_ticket".to_string(),
        closure_operation_key: None,
        current_closure: None,
        legacy_handoff: None,
    })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct TicketSummaryCursorEnvelope {
    version: u8,
    fingerprint: String,
    position: SqliteTicketListCursor,
}

pub(crate) fn make_ticket_summary_cursor(
    fingerprint: &str,
    position: SqliteTicketListCursor,
) -> String {
    make_query_cursor(
        &serde_json::to_string(&TicketSummaryCursorEnvelope {
            version: 1,
            fingerprint: fingerprint.to_string(),
            position,
        })
        .expect("ticket summary cursor must serialize"),
        "",
    )
}

pub(crate) fn parse_ticket_summary_cursor(
    value: &str,
    expected_fingerprint: &str,
) -> Result<SqliteTicketListCursor> {
    let (encoded, trailing) = parse_query_cursor(value)?;
    if !trailing.is_empty() {
        return Err(Error::InvalidRecordId("cursor is malformed".to_string()));
    }
    let cursor: TicketSummaryCursorEnvelope = serde_json::from_str(&encoded)
        .map_err(|_| Error::InvalidRecordId("cursor is malformed".to_string()))?;
    if cursor.version != 1 || cursor.fingerprint != expected_fingerprint {
        return Err(Error::InvalidRecordId(
            "cursor does not match the current ticket filters or sort".to_string(),
        ));
    }
    Ok(cursor.position)
}

fn workspace_action_priority_name(priority: TicketWorkspaceActionPriority) -> &'static str {
    match priority {
        TicketWorkspaceActionPriority::ReadyForQueue => "ready_for_queue",
        TicketWorkspaceActionPriority::ActiveWork => "active_work",
        TicketWorkspaceActionPriority::Background => "background",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::store::WorkspaceRecord;

    fn actor() -> merge_request::WorkerIdentity {
        merge_request::WorkerIdentity {
            runtime_id: "runtime-1".to_string(),
            worker_id: "worker-1".to_string(),
        }
    }

    fn reviewed_merge_request(decision: ReviewDecision, revoked: bool) -> MergeRequest {
        let requested_at = DateTime::parse_from_rfc3339("2026-01-01T00:03:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let reviewed_at = DateTime::parse_from_rfc3339("2026-01-01T00:04:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let reviewer = actor();
        let mut thread = vec![
            MergeRequestThreadEvent::ReviewRequested(merge_request::ReviewRequestedEvent {
                event_id: "request-1".to_string(),
                sequence: 1,
                subject_ref: "commit-1".to_string(),
                ticket_content_digest: "ticket-content-1".to_string(),
                ticket_merge_request_subjects: vec![merge_request::MergeRequestReviewSubject {
                    merge_request_id: "mr-1".to_string(),
                    subject_ref: "commit-1".to_string(),
                }],
                requested_by: reviewer.clone(),
                reviewer: reviewer.clone(),
                created_at: requested_at,
            }),
            MergeRequestThreadEvent::Review(merge_request::ReviewEvent {
                event_id: "review-1".to_string(),
                sequence: 2,
                request_event_id: "request-1".to_string(),
                subject_ref: "commit-1".to_string(),
                ticket_content_digest: "ticket-content-1".to_string(),
                ticket_merge_request_subjects: vec![merge_request::MergeRequestReviewSubject {
                    merge_request_id: "mr-1".to_string(),
                    subject_ref: "commit-1".to_string(),
                }],
                decision,
                body: "review body".to_string(),
                findings: Vec::new(),
                reviewer: reviewer.clone(),
                created_at: reviewed_at,
            }),
        ];
        if revoked {
            thread.push(MergeRequestThreadEvent::ReviewRevoked(
                merge_request::ReviewRevokedEvent {
                    event_id: "revoke-1".to_string(),
                    sequence: 3,
                    review_event_id: "review-1".to_string(),
                    subject_ref: "commit-1".to_string(),
                    reason: "stale".to_string(),
                    revoked_by: reviewer,
                    created_at: reviewed_at + chrono::Duration::minutes(1),
                },
            ));
        }
        MergeRequest {
            workspace_id: "workspace-1".to_string(),
            merge_request_id: "mr-1".to_string(),
            repository_id: "main".to_string(),
            state: if decision == ReviewDecision::Approve {
                MergeRequestState::Integration {
                    started_by: "review-1".into(),
                }
            } else {
                MergeRequestState::Implementation {}
            },
            selector_from: Some("work/ticket-1".to_string()),
            selector_to: "orchestration".to_string(),
            ticket_ids: vec!["ticket-1".to_string()],
            thread,
            created_at: requested_at,
            updated_at: reviewed_at,
        }
    }

    fn ticket_event(kind: &str, at: &str, changes: Option<&str>) -> TicketEvent {
        let mut attributes = BTreeMap::new();
        if let Some(changes) = changes {
            attributes.insert("changes".to_string(), changes.to_string());
        }
        TicketEvent {
            event_ref: format!("event:{kind}:{at}"),
            is_initial: false,
            edited_at: None,
            edited_by: None,
            kind: ticket::TicketEventKind::Other(kind.to_string()),
            author: Some("coder".to_string()),
            at: Some(at.to_string()),
            status: None,
            from: None,
            to: None,
            reason: None,
            state_field: None,
            heading: None,
            body: ticket::MarkdownText::new(kind),
            attributes,
            references: Vec::new(),
        }
    }

    #[test]
    fn edited_initial_post_marks_rescope_but_discussion_edits_do_not() {
        let evidence = TicketEvidenceSummary {
            missing: vec!["review_after_rescope".into()],
            ..Default::default()
        };
        let mut post = ticket_event("comment", "2026-10-13T00:00:00Z", None);
        post.kind = ticket::TicketEventKind::Comment;
        post.is_initial = true;
        assert!(!ticket_attention_matches(
            &evidence,
            false,
            &[post.clone()],
            "stale_after_rescope"
        ));
        post.edited_at = Some("2026-10-13T01:00:00Z".into());
        assert!(ticket_attention_matches(
            &evidence,
            false,
            &[post.clone()],
            "stale_after_rescope"
        ));
        post.is_initial = false;
        assert!(!ticket_attention_matches(
            &evidence,
            false,
            &[post],
            "stale_after_rescope"
        ));
    }

    fn unavailable_source(
        code: &str,
    ) -> std::result::Result<String, server_api::MergeRequestRefDiagnostic> {
        Err(server_api::MergeRequestRefDiagnostic {
            code: code.into(),
            message: "Provider unavailable".into(),
        })
    }

    fn merged_request() -> MergeRequest {
        let mut request = reviewed_merge_request(ReviewDecision::Approve, false);
        request.state = MergeRequestState::Completed {
            completion: merge_request::MergeRequestCompletion::Published {
                started_by: "review-1".into(),
                merge_event_id: "merge-1".into(),
            },
        };
        request
            .thread
            .push(MergeRequestThreadEvent::Merge(merge_request::MergeEvent {
                owner_operation_id: None,
                event_id: "merge-1".into(),
                sequence: 3,
                operation_id: "operation-1".into(),
                approval_event_id: "review-1".into(),
                approved_source_ref: "commit-1".into(),
                target_ref_before: "target-1".into(),
                target_ref_after: "commit-1".into(),
                strategy: merge_request::MergeStrategy::FastForward,
                resolution: merge_request::ConflictResolution::None,
                merged_by: actor(),
                created_at: request.updated_at,
            }));
        request
    }

    fn project_evidence(
        requests: &[MergeRequest],
        content_digest: &str,
        observations: &[std::result::Result<String, server_api::MergeRequestRefDiagnostic>],
    ) -> (Vec<TicketMergeRequestSummary>, TicketEvidenceSummary) {
        let summaries = requests
            .iter()
            .zip(observations)
            .map(|(request, observation)| {
                merge_request_summary(
                    request.clone(),
                    request.repository_id.clone(),
                    observation.clone(),
                )
            })
            .collect::<Vec<_>>();
        let approved = ticket_requirement_approved(requests, &summaries, content_digest);
        let evidence = ticket_evidence_summary(&["main", "other"], &summaries, approved);
        (summaries, evidence)
    }

    #[test]
    fn open_source_movement_changes_and_revocation_fail_closed() {
        for (decision, revoked, source, approved, changes) in [
            (ReviewDecision::Approve, false, "commit-1", true, false),
            (ReviewDecision::Approve, false, "commit-2", false, false),
            (ReviewDecision::Approve, true, "commit-1", false, false),
            (
                ReviewDecision::RequestChanges,
                false,
                "commit-1",
                false,
                true,
            ),
        ] {
            let (summaries, evidence) = project_evidence(
                &[reviewed_merge_request(decision, revoked)],
                "ticket-content-1",
                &[Ok(source.into())],
            );
            assert_eq!(evidence.complete_for_integration, approved);
            assert_eq!(evidence.unresolved_request_changes, changes);
            assert_eq!(summaries[0].current_subject_ref.as_deref(), Some(source));
            assert_eq!(
                ticket_evidence_matches(&evidence, "approved_review"),
                approved
            );
        }
    }

    #[test]
    fn unobservable_open_source_is_unknown_not_stale_after_rescope() {
        let events = [ticket_event(
            "item_edit",
            "2026-01-01T00:05:00Z",
            Some("body"),
        )];
        let (summaries, evidence) = project_evidence(
            &[reviewed_merge_request(ReviewDecision::Approve, false)],
            "ticket-content-2",
            &[unavailable_source("source_ref_provider_timeout")],
        );
        assert!(
            matches!(&summaries[0].source_ref_observation, server_api::TicketSourceRefObservation::Unavailable { code } if code == "source_ref_provider_timeout")
        );
        assert_eq!(evidence.review_status.as_deref(), Some("unknown"));
        assert!(evidence.missing.contains(&"source_ref_unavailable".into()));
        assert!(!evidence.missing.contains(&"review_after_rescope".into()));
        assert!(!ticket_attention_matches(
            &evidence,
            false,
            &events,
            "stale_after_rescope"
        ));
        assert!(ticket_attention_matches(
            &evidence,
            false,
            &events,
            "missing_evidence"
        ));
        assert!(!ticket_evidence_matches(&evidence, "approved_review"));
    }

    #[test]
    fn merged_evidence_uses_immutable_result_despite_deleted_moved_or_unavailable_source() {
        for observation in [
            Ok("moved-source".into()),
            unavailable_source("source_ref_not_found"),
            unavailable_source("source_ref_provider_unavailable"),
            unavailable_source("source_ref_runtime_unavailable"),
        ] {
            let (summaries, evidence) =
                project_evidence(&[merged_request()], "ticket-content-1", &[observation]);
            assert_eq!(
                summaries[0].current_subject_ref.as_deref(),
                Some("commit-1")
            );
            assert_eq!(
                summaries[0].source_ref_observation,
                server_api::TicketSourceRefObservation::NotRequired {}
            );
            assert_eq!(
                summaries[0].review_submitted_at.as_deref(),
                Some("2026-01-01T00:04:00+00:00")
            );
            assert!(evidence.complete_for_integration, "{:?}", evidence.missing);
            assert!(ticket_evidence_matches(&evidence, "approved_review"));
            assert!(!ticket_attention_matches(
                &evidence,
                false,
                &[],
                "missing_evidence"
            ));
        }
    }

    #[test]
    fn merged_state_does_not_create_missing_mismatched_or_revoked_approval() {
        for case in ["merge", "approval", "source", "request", "revoked"] {
            let mut request = merged_request();
            match case {
                "merge" => request
                    .thread
                    .retain(|event| !matches!(event, MergeRequestThreadEvent::Merge(_))),
                "approval" => request
                    .thread
                    .retain(|event| !matches!(event, MergeRequestThreadEvent::Review(_))),
                "request" => request
                    .thread
                    .retain(|event| !matches!(event, MergeRequestThreadEvent::ReviewRequested(_))),
                "source" => {
                    if let MergeRequestThreadEvent::Merge(merge) =
                        request.thread.last_mut().unwrap()
                    {
                        merge.approved_source_ref = "wrong-source".into();
                    }
                }
                "revoked" => request.thread.extend(
                    reviewed_merge_request(ReviewDecision::Approve, true)
                        .thread
                        .into_iter()
                        .filter(|event| matches!(event, MergeRequestThreadEvent::ReviewRevoked(_))),
                ),
                _ => unreachable!(),
            }
            let (summaries, evidence) = project_evidence(
                &[request],
                "ticket-content-1",
                &[unavailable_source("source_ref_not_found")],
            );
            assert!(summaries[0].integration_evidence_error.is_some(), "{case}");
            assert!(!evidence.approved_current_subject, "{case}");
            assert!(!evidence.complete_for_integration, "{case}");
            assert!(
                evidence.missing.contains(&"integration_evidence".into()),
                "{case}"
            );
        }
    }

    fn approve_snapshot(
        request: &mut MergeRequest,
        content_digest: &str,
        subjects: Vec<merge_request::MergeRequestReviewSubject>,
    ) {
        let sequence = request
            .thread
            .iter()
            .map(|event| event.sequence())
            .max()
            .unwrap_or(0)
            + 1;
        let mut reviewed = reviewed_merge_request(ReviewDecision::Approve, false);
        for event in &mut reviewed.thread {
            match event {
                MergeRequestThreadEvent::ReviewRequested(review) => {
                    review.event_id = format!("request-{sequence}");
                    review.sequence = sequence;
                    review.ticket_content_digest = content_digest.into();
                    review.ticket_merge_request_subjects = subjects.clone();
                }
                MergeRequestThreadEvent::Review(review) => {
                    review.event_id = format!("review-{sequence}");
                    review.request_event_id = format!("request-{sequence}");
                    review.sequence = sequence + 1;
                    review.ticket_content_digest = content_digest.into();
                    review.ticket_merge_request_subjects = subjects.clone();
                }
                _ => unreachable!(),
            }
        }
        request.thread.extend(reviewed.thread);
    }

    #[test]
    fn exact_ticket_content_and_multi_result_snapshot_require_fresh_attestation_not_later_dates() {
        let mut requests = vec![
            merged_request(),
            reviewed_merge_request(ReviewDecision::Approve, false),
        ];
        requests[1].merge_request_id = "mr-2".into();
        requests[1].repository_id = "other".into();
        let observations = [
            unavailable_source("source_ref_not_found"),
            Ok("commit-1".into()),
        ];
        let (_, stale) = project_evidence(&requests, "ticket-content-1", &observations);
        assert!(stale.approved_current_subject);
        assert!(!stale.review_after_rescope); // linked set grew, even though dates did not change
        assert!(!ticket_evidence_matches(&stale, "approved_review"));
        let snapshot = vec![
            merge_request::MergeRequestReviewSubject {
                merge_request_id: "mr-1".into(),
                subject_ref: "commit-1".into(),
            },
            merge_request::MergeRequestReviewSubject {
                merge_request_id: "mr-2".into(),
                subject_ref: "commit-1".into(),
            },
        ];
        approve_snapshot(&mut requests[0], "ticket-content-2", snapshot);
        let (summaries, fresh) = project_evidence(&requests, "ticket-content-2", &observations);
        assert!(fresh.complete_for_integration);
        assert_eq!(summaries[0].review_excerpt.as_deref(), Some("review body"));
        assert!(
            !project_evidence(&requests, "ticket-content-3", &observations)
                .1
                .complete_for_integration
        );
        // Complete the second result: the exact approved source set is unchanged.
        let mut other_result = merged_request();
        if let MergeRequestThreadEvent::Merge(merge) = other_result.thread.pop().unwrap() {
            requests[1]
                .thread
                .push(MergeRequestThreadEvent::Merge(merge));
        }
        requests[1].state = MergeRequestState::Completed {
            completion: merge_request::MergeRequestCompletion::Published {
                started_by: "review-1".into(),
                merge_event_id: "merge-1".into(),
            },
        };
        assert!(
            project_evidence(&requests, "ticket-content-2", &observations)
                .1
                .complete_for_integration
        );
        assert!(
            !project_evidence(&requests[..1], "ticket-content-2", &observations[..1])
                .1
                .complete_for_integration
        );
        let events = [ticket_event(
            "item_edit",
            "2026-01-01T00:00:00Z",
            Some("body"),
        )];
        let stale = project_evidence(&requests, "ticket-content-3", &observations).1;
        assert!(ticket_attention_matches(
            &stale,
            false,
            &events,
            "stale_after_rescope"
        ));
    }

    #[test]
    fn write_targets_are_authorized_not_mandatory_and_closed_requests_are_not_ready() {
        let target = |repository_key: &str, access| ticket::TicketTarget {
            repository_key: repository_key.into(),
            ref_selector: Some("develop".into()),
            access,
        };
        assert_eq!(
            ticket_write_target_repository_keys(&[
                target("main", ticket::TicketTargetAccess::ReadWrite),
                target("docs", ticket::TicketTargetAccess::ReadOnly)
            ]),
            vec!["main"]
        );
        let (summaries, _) = project_evidence(
            &[merged_request()],
            "ticket-content-1",
            &[unavailable_source("unused")],
        );
        assert!(
            ticket_evidence_summary(&["main", "other"], &summaries, true).complete_for_integration
        );
        assert!(ticket_evidence_summary(&["docs"], &summaries, true).has_merge_request);
        let mut closed = reviewed_merge_request(ReviewDecision::Approve, false);
        closed.state = MergeRequestState::Canceled {
            from: merge_request::MergeRequestCancellationOrigin::Legacy {},
        };
        assert!(
            !project_evidence(&[closed], "ticket-content-1", &[Ok("commit-1".into())])
                .1
                .complete_for_integration
        );
    }

    #[tokio::test]
    async fn unfinished_dependencies_remain_diagnostic_and_queryable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.db");
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "w".into(),
                owner_account_id: "owner-account".into(),
                display_name: "W".into(),
                state: "active".into(),
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .await
            .unwrap();
        let backend = SqliteTicketBackend::open_verified(&path, "w").unwrap();
        let dependent = backend
            .create(ticket::NewTicket::new(
                "Partial investigation without resources",
            ))
            .unwrap();
        let prerequisite = backend
            .create(ticket::NewTicket::new("Unfinished prerequisite"))
            .unwrap();
        backend
            .add_ticket_relation(
                dependent.id.clone().into(),
                ticket::NewTicketRelation {
                    kind: ticket::TicketRelationKind::DependsOn,
                    target: prerequisite.id.clone(),
                    note: Some("Partial work can proceed".into()),
                    author: Some("owner-account".into()),
                },
            )
            .unwrap();
        let authority = SqliteWorkspaceAuthority::new(&path, "w").unwrap();
        let detail = authority.ticket(&dependent.id).unwrap();
        assert!(detail.targets.is_empty());
        assert_eq!(detail.relations.blockers.len(), 1);
        assert_eq!(
            detail.relations.blockers[0].blocking_ticket,
            prerequisite.id
        );
        assert_eq!(detail.relations.outgoing[0].kind, "depends_on");
        let blocked = authority
            .query_tickets(TicketQueryRequest {
                attention: vec![server_api::TicketAttention::Blocked],
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert_eq!(blocked.items.len(), 1);
        assert_eq!(blocked.items[0].id, dependent.id);
        assert_eq!(blocked.items[0].unresolved_blocker_count, 1);
        let prerequisite_detail = authority.ticket(&prerequisite.id).unwrap();
        assert_eq!(prerequisite_detail.state.as_str(), "open");
    }

    #[tokio::test]
    async fn ticket_detail_projects_worker_involvement_across_case_states() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.db");
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "w".into(),
                owner_account_id: "owner-account".into(),
                display_name: "W".into(),
                state: "active".into(),
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .await
            .unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        store
            .upsert_worker_registry(&crate::store::WorkerRegistryRecord {
                workspace_id: "w".into(),
                worker: worker_runtime::identity::RuntimeWorkerRef::new("runtime", "worker"),
                display_name: "Worker".into(),
                profile: Some("builtin:default".into()),
                retention_state: "normal".into(),
                transcript_ref: None,
                session_ref: None,
                summary_ref: None,
                diagnostics_ref: None,
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .unwrap();
        let backend = SqliteTicketBackend::open_verified(&path, "w").unwrap();
        let ticket = backend
            .create(ticket::NewTicket::new("Explicit work"))
            .unwrap();
        let record = backend
            .add_related_worker(
                ticket.id.clone().into(),
                ticket::TicketRelatedWorkerAddRequest {
                    runtime_id: "runtime".into(),
                    worker_id: "worker".into(),
                    operation_key: "related-worker".into(),
                },
                &serde_json::json!({"account_id":"owner-account"}),
                "owner-account",
            )
            .unwrap();
        let authority = SqliteWorkspaceAuthority::new(&path, "w").unwrap();
        for state in ["open", "closed"] {
            conn.execute(
                "UPDATE typed_tickets SET workflow_state=?1 WHERE ticket_id=?2",
                rusqlite::params![state, ticket.id],
            )
            .unwrap();
            let detail = authority.ticket(&ticket.id).unwrap();
            assert_eq!(detail.state.as_str(), state);
            assert_eq!(detail.related_workers.items.len(), 1);
            assert_eq!(detail.related_workers.items[0].record, record);
        }
    }

    #[tokio::test]
    async fn sqlite_workspace_authority_reads_sqlite_records_without_filesystem_authority() {
        let dir = tempfile::tempdir().unwrap();
        write_ticket(dir.path(), "00000000001J2", "Read bridge", "ready");
        write_ticket(dir.path(), "00000000001J5", "Second ticket", "queued");
        write_ticket(dir.path(), "00000000001J6", "Third ticket", "planning");
        let db_path = dir.path().join("workspace.db");
        let store = SqliteWorkspaceStore::open_for_test(&db_path).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace-test".to_string(),
                owner_account_id: "owner-account".to_string(),
                display_name: "Workspace Test".to_string(),
                state: "active".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
            })
            .await
            .unwrap();
        // Seed the active control-plane authority directly. The malformed legacy
        // tree above is retained only as ignored regression input.
        SqliteTicketBackend::open_verified(&db_path, "workspace-test").unwrap();
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                r#"
INSERT INTO typed_tickets (
    workspace_id, ticket_id, slug, title, status, kind, priority,
    created_at, updated_at, workflow_state, workflow_state_explicit
) VALUES
    ('workspace-test', '00000000001J2', '00000000001J2', 'Read bridge', 'open', 'ticket', 'P2',
     '2026-01-01T00:00:00Z', '2026-01-03T00:00:00Z', 'open', 1),
    ('workspace-test', '00000000001J5', '00000000001J5', 'Second ticket', 'open', 'ticket', 'P2',
     '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z', 'open', 1),
    ('workspace-test', '00000000001J6', '00000000001J6', 'Third ticket', 'open', 'ticket', 'P2',
     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 'open', 1);

INSERT INTO typed_ticket_events (
    workspace_id, ticket_id, event_index, event_ref, kind, author, at, body
) VALUES
    ('workspace-test', '00000000001J2', -1, '00000000001J2:-1', 'comment', 'test', '2026-01-01T00:00:00Z', 'Ticket body'),
    ('workspace-test', '00000000001J5', -1, '00000000001J5:-1', 'comment', 'test', '2026-01-01T00:00:00Z', 'Ticket body'),
    ('workspace-test', '00000000001J6', -1, '00000000001J6:-1', 'comment', 'test', '2026-01-01T00:00:00Z', 'Ticket body');
"#,
            )
            .unwrap();
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute(
                "UPDATE typed_ticket_events SET body = ?3 WHERE workspace_id = ?1 AND ticket_id = ?2 AND event_index = -1",
                rusqlite::params![
                    "workspace-test",
                    "00000000001J2",
                    format!(
                        "Ticket body.\n{}\nDeep Ticket marker.\n",
                        "x".repeat(70_000)
                    )
                ],
            )
            .unwrap();
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                r#"
INSERT INTO workspace_resource_keys (
    workspace_id, resource_kind, resource_id, sequence, resource_key, allocated_at
) VALUES
    ('workspace-test', 'ticket', '00000000001J2', 1, 'T-1', '2026-01-01T00:00:00Z'),
    ('workspace-test', 'ticket', '00000000001J5', 2, 'T-2', '2026-01-01T00:00:00Z'),
    ('workspace-test', 'ticket', '00000000001J6', 3, 'T-3', '2026-01-01T00:00:00Z');
INSERT INTO workspace_resource_key_counters (workspace_id, resource_kind, next_sequence)
VALUES ('workspace-test', 'ticket', 4);
"#,
            )
            .unwrap();
        let authority = SqliteWorkspaceAuthority::new(&db_path, "workspace-test").unwrap();
        authority
            .ticket_backend
            .add_event(
                TicketIdOrSlug::Id("00000000001J2".to_string()),
                ticket::NewTicketEvent::new(
                    ticket::TicketEventKind::Other("historical_signal".to_string()),
                    format!("{} Historical event marker.", "z".repeat(2_000)),
                ),
            )
            .unwrap();
        for index in 0..110 {
            authority
                .ticket_backend
                .add_event(
                    TicketIdOrSlug::Id("00000000001J2".to_string()),
                    ticket::NewTicketEvent::new(
                        ticket::TicketEventKind::Comment,
                        format!("Filler event {index}."),
                    ),
                )
                .unwrap();
        }
        authority
            .ticket_backend
            .add_ticket_relation(
                TicketIdOrSlug::Id("00000000001J2".to_string()),
                ticket::NewTicketRelation {
                    kind: ticket::TicketRelationKind::Related,
                    target: "00000000001J5".to_string(),
                    note: Some(
                        "mentions unrelated id 00000000001J9 and kind duplicate_of".to_string(),
                    ),
                    author: Some("tester".to_string()),
                },
            )
            .unwrap();
        authority
            .ticket_backend
            .add_ticket_relation(
                TicketIdOrSlug::Id("00000000001J2".to_string()),
                ticket::NewTicketRelation {
                    kind: ticket::TicketRelationKind::DependsOn,
                    target: "00000000001J5".to_string(),
                    note: Some("queued dependency with a transitive blocker".to_string()),
                    author: Some("tester".to_string()),
                },
            )
            .unwrap();
        authority
            .ticket_backend
            .add_ticket_relation(
                TicketIdOrSlug::Id("00000000001J5".to_string()),
                ticket::NewTicketRelation {
                    kind: ticket::TicketRelationKind::DependsOn,
                    target: "00000000001J6".to_string(),
                    note: Some("transitive planning dependency".to_string()),
                    author: Some("tester".to_string()),
                },
            )
            .unwrap();
        let tickets = authority.list_tickets(20).unwrap();
        assert_eq!(tickets.record_authority, "workspace-sqlite");
        assert_eq!(tickets.items[0].record_source, "sqlite_yoi_ticket");
        assert_eq!(tickets.items[0].id, "00000000001J2");
        assert_eq!(tickets.items[0].state.as_str(), "open");
        assert_eq!(tickets.items[0].workspace_action_priority, "background");
        let ticket_by_key = authority.ticket(&tickets.items[0].resource_key).unwrap();
        assert_eq!(ticket_by_key.id, tickets.items[0].id);

        let ticket = authority.ticket("00000000001J2").unwrap();
        assert!(ticket.body.contains("Ticket body"));
        assert!(ticket.body_truncated);
        assert!(!ticket.body.contains("Deep Ticket marker"));
        assert!(!ticket.content_digest.is_empty());
        assert_eq!(ticket.event_page.returned, ticket.events.len());
        let ticket_query = authority
            .query_tickets(TicketQueryRequest {
                query: Some("Deep Ticket marker".to_string()),
                states: vec![ticket::TicketState::Open],
                attention: vec![server_api::TicketAttention::MissingCommit],
                limit: Some(1),
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert_eq!(ticket_query.items.len(), 1);
        assert_eq!(ticket_query.items[0].id, "00000000001J2");
        assert!(
            ticket_query.items[0]
                .matched_fields
                .contains(&"body".to_string())
        );
        assert_eq!(ticket_query.page.limit, 1);
        let no_review = authority
            .query_tickets(TicketQueryRequest {
                review_status: Some("none".to_string()),
                sort: Some("updated_desc".to_string()),
                limit: Some(10),
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert!(
            no_review
                .items
                .iter()
                .any(|item| item.id == "00000000001J2"),
            "review-status storage predicate must query the authoritative MR thread schema"
        );
        authority
            .query_tickets(TicketQueryRequest {
                review_status: Some("changes_requested".to_string()),
                limit: Some(10),
                ..TicketQueryRequest::default()
            })
            .expect("accepted review-status alias must execute");
        let historical_event_query = authority
            .query_tickets(TicketQueryRequest {
                query: Some("Historical event marker".to_string()),
                event_kinds: vec!["historical_signal".to_string()],
                limit: Some(1),
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert_eq!(historical_event_query.items.len(), 1);
        let matching_event = historical_event_query.items[0]
            .matching_event
            .as_ref()
            .expect("matching historical event");
        assert_eq!(matching_event.kind, "historical_signal");
        assert!(matching_event.excerpt.contains("Historical event marker"));
        assert!(
            historical_event_query.items[0]
                .snippet
                .as_deref()
                .is_some_and(|snippet| snippet.contains("Historical event marker"))
        );
        let note_only_id = authority
            .query_tickets(TicketQueryRequest {
                related_ticket_id: Some("00000000001J9".to_string()),
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert!(note_only_id.items.is_empty());
        let note_only_kind = authority
            .query_tickets(TicketQueryRequest {
                relation_kind: Some("duplicate_of".to_string()),
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert!(note_only_kind.items.is_empty());
        let crossed_relation_filters = authority
            .query_tickets(TicketQueryRequest {
                related_ticket_id: Some("00000000001J6".to_string()),
                relation_kind: Some("related".to_string()),
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert!(crossed_relation_filters.items.is_empty());
        let exact_relation = authority
            .query_tickets(TicketQueryRequest {
                related_ticket_id: Some("00000000001J5".to_string()),
                relation_kind: Some("related".to_string()),
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert_eq!(exact_relation.items.len(), 1);
        assert_eq!(exact_relation.items[0].id, "00000000001J2");
        let incoming_relation = authority
            .query_tickets(TicketQueryRequest {
                related_ticket_id: Some("00000000001J2".to_string()),
                relation_kind: Some("related".to_string()),
                limit: Some(10),
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert_eq!(incoming_relation.items.len(), 1);
        assert_eq!(incoming_relation.items[0].id, "00000000001J5");
        let summary_page = authority
            .list_ticket_page(TicketListProjectionRequest {
                states: vec!["open".to_string()],
                limit: Some(1),
                cursor: None,
            })
            .unwrap();
        assert_eq!(summary_page.items.len(), 1);
        assert!(summary_page.page.has_more);
        let mismatched_summary_cursor = authority.list_ticket_page(TicketListProjectionRequest {
            states: vec!["closed".to_string()],
            limit: Some(1),
            cursor: summary_page.page.next_cursor,
        });
        assert!(matches!(
            mismatched_summary_cursor,
            Err(Error::InvalidRecordId(_))
        ));

        let first_page = authority
            .query_tickets(TicketQueryRequest {
                sort: Some("title".to_string()),
                limit: Some(1),
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert!(first_page.page.has_more);
        let second_page = authority
            .query_tickets(TicketQueryRequest {
                sort: Some("title".to_string()),
                limit: Some(1),
                cursor: first_page.page.next_cursor.clone(),
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert_eq!(second_page.items.len(), 1);
        assert_ne!(first_page.items[0].id, second_page.items[0].id);
        assert!(second_page.page.has_more);
        let mismatched_cursor = authority.query_tickets(TicketQueryRequest {
            sort: Some("updated_desc".to_string()),
            limit: Some(1),
            cursor: first_page.page.next_cursor.clone(),
            ..TicketQueryRequest::default()
        });
        assert!(matches!(mismatched_cursor, Err(Error::InvalidRecordId(_))));
        let third_page = authority
            .query_tickets(TicketQueryRequest {
                sort: Some("title".to_string()),
                limit: Some(1),
                cursor: second_page.page.next_cursor.clone(),
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert_eq!(third_page.items.len(), 1);
        assert!(!third_page.page.has_more);

        // Priority ties use the same ordering and key on every page, even
        // though current cases all project the same background priority.
        let mut priority = TicketQueryRequest {
            sort: Some("priority".into()),
            limit: Some(1),
            ..TicketQueryRequest::default()
        };
        let mut seen = std::collections::BTreeSet::new();
        for has_more in [true, true, false] {
            let response = authority.query_tickets(priority.clone()).unwrap();
            assert_eq!(response.items.len(), 1);
            assert!(seen.insert(response.items[0].id.clone()));
            assert_eq!(response.page.has_more, has_more);
            priority.cursor = response.page.next_cursor;
        }

        // No durable MRs are linked in this fixture. The first page scans two
        // candidates with no evidence matches; its continuation must advance.
        let mut evidence = TicketQueryRequest {
            evidence: vec!["merge_request".into()],
            limit: Some(1),
            ..TicketQueryRequest::default()
        };
        let first = authority.query_tickets(evidence.clone()).unwrap();
        assert!(first.items.is_empty());
        assert_eq!(first.page.source_limit, Some(2));
        assert!(first.page.source_truncated);
        evidence.cursor = Some(first.page.next_cursor.expect("scan continuation"));
        let last = authority.query_tickets(evidence).unwrap();
        assert!(last.items.is_empty());
        assert!(!last.page.has_more);
    }

    #[tokio::test]
    async fn ticket_reads_and_queries_respect_workspace_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("workspace.db");
        let store = SqliteWorkspaceStore::open_for_test(&db_path).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace-test".to_string(),
                owner_account_id: "owner-account".to_string(),
                display_name: "Workspace Test".to_string(),
                state: "active".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
            })
            .await
            .unwrap();
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                r#"
INSERT INTO typed_tickets (
    workspace_id, ticket_id, slug, title, status, kind, priority,
    workflow_state, workflow_state_explicit
) VALUES
    ('workspace-test', '00000000001J2', 'ticket-j2', 'Ticket J2', 'open', 'task', 'normal', 'open', 1),
    ('workspace-test', '00000000001J3', 'ticket-j3', 'Ticket J3', 'open', 'task', 'normal', 'open', 1);
INSERT INTO typed_ticket_events (workspace_id, ticket_id, event_index, event_ref, kind, body)
VALUES
    ('workspace-test', '00000000001J2', -1, '00000000001J2:-1', 'comment', ''),
    ('workspace-test', '00000000001J3', -1, '00000000001J3:-1', 'comment', '');
INSERT INTO workspace_resource_keys (
    workspace_id, resource_kind, resource_id, sequence, resource_key, allocated_at
) VALUES
    ('workspace-test', 'ticket', '00000000001J2', 1, 'T-1', '2026-01-01T00:00:00Z'),
    ('workspace-test', 'ticket', '00000000001J3', 2, 'T-2', '2026-01-01T00:00:00Z');
INSERT INTO workspace_resource_key_counters (workspace_id, resource_kind, next_sequence)
VALUES ('workspace-test', 'ticket', 3);
"#,
            )
            .unwrap();
        let authority = SqliteWorkspaceAuthority::new(&db_path, "workspace-test").unwrap();

        let ticket = authority.ticket("T-1").unwrap();
        assert_eq!(ticket.id, "00000000001J2");
        assert_eq!(ticket.title, "Ticket J2");
        assert_eq!(ticket.state.as_str(), "open");
        assert!(ticket.migration_origin.is_none());
        let old_fixture = serde_json::to_value(&ticket).unwrap();
        assert!(old_fixture.get("migration_origin").is_none());
        assert!(
            serde_json::from_value::<TicketDetail>(old_fixture.clone())
                .unwrap()
                .migration_origin
                .is_none()
        );
        let mut null_fixture = old_fixture;
        null_fixture["migration_origin"] = serde_json::Value::Null;
        assert!(
            serde_json::from_value::<TicketDetail>(null_fixture)
                .unwrap()
                .migration_origin
                .is_none()
        );
        store.with_conn(|connection| {
            connection.execute(
                "INSERT INTO ticket_objective_origins(workspace_id,objective_id,ticket_id,resource_key,state,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params!["workspace-test", "retired-origin", &ticket.id, "O-17", "paused", "2025-01-01T00:00:00Z", "2025-02-01T00:00:00Z"],
            )?;
            Ok(())
        }).unwrap();
        let migrated = authority
            .show_ticket("T-1", TicketShowRequest::default())
            .unwrap();
        assert_eq!(migrated.title, ticket.title);
        assert_eq!(migrated.initial_post, ticket.initial_post);
        assert_eq!(migrated.state, ticket.state);
        let origin_wire = serde_json::json!({
            "objective_id":"retired-origin", "resource_key":"O-17", "state":"paused",
            "created_at":"2025-01-01T00:00:00Z", "updated_at":"2025-02-01T00:00:00Z"
        });
        assert_eq!(
            serde_json::to_value(&migrated.migration_origin).unwrap(),
            origin_wire
        );
        assert_eq!(
            serde_json::from_value::<TicketDetail>(serde_json::to_value(&migrated).unwrap())
                .unwrap(),
            migrated
        );
        assert!(authority.ticket("T-2").unwrap().migration_origin.is_none());
        assert_eq!(
            authority
                .show_ticket("T-2", TicketShowRequest::default())
                .unwrap()
                .id,
            "00000000001J3"
        );
        let query = authority
            .query_tickets(TicketQueryRequest {
                query: Some("Ticket J2".to_string()),
                ..TicketQueryRequest::default()
            })
            .unwrap();
        assert_eq!(query.items.len(), 1);
        assert_eq!(query.items[0].id, ticket.id);
        assert!(
            query.items[0]
                .matched_fields
                .iter()
                .any(|field| field == "title")
        );

        let other = SqliteWorkspaceAuthority::new(&db_path, "workspace-other").unwrap();
        assert!(other.ticket_migration_origin(&ticket.id).unwrap().is_none());
        assert!(matches!(
            other.ticket("T-1"),
            Err(Error::Ticket(ticket::TicketError::NotFound(_)))
        ));
        assert!(matches!(
            other.ticket(&ticket.id),
            Err(Error::Ticket(ticket::TicketError::NotFound(_)))
        ));
        assert!(other.list_tickets(20).unwrap().items.is_empty());
        assert!(
            other
                .query_tickets(TicketQueryRequest::default())
                .unwrap()
                .items
                .is_empty()
        );
    }

    #[test]
    fn does_not_read_legacy_ticket_files_without_sqlite_import() {
        let dir = tempfile::tempdir().unwrap();
        write_ticket(dir.path(), "00000000001J5", "Legacy file", "ready");
        let db_path = dir.path().join("workspace.db");

        let authority = SqliteWorkspaceAuthority::new(&db_path, "workspace-test").unwrap();
        let tickets = authority.list_tickets(20).unwrap();
        assert!(tickets.items.is_empty());
    }

    fn write_ticket(root: &Path, id: &str, title: &str, state: &str) {
        write_ticket_at(&root.join(".yoi/tickets"), id, title, state);
    }

    fn write_ticket_at(ticket_root: &Path, id: &str, title: &str, state: &str) {
        let ticket_dir = ticket_root.join(id);
        fs::create_dir_all(&ticket_dir).unwrap();
        fs::write(
            ticket_dir.join("item.md"),
            format!(
                r#"---
title: "{title}"
state: "{state}"
created_at: "2026-01-01T00:00:00Z"
updated_at: "2026-01-02T00:00:00Z"
---

Ticket body.
{padding}
Deep Ticket marker.
"#,
                padding = "x".repeat(70_000),
            ),
        )
        .unwrap();
        fs::write(ticket_dir.join("thread.md"), "").unwrap();
    }
}
