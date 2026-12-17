use server_api::{
    BrowserCreateWorkerResponse, BrowserWorkspaceOrchestratorResponse,
    CreateWorkspaceWorkerRequest, ListResponse, RevokeRuntimeTrustKeyRequest,
    RuntimeTrustKeyRevealResponse, SubjektivMemoryChangesQuery, SubjektivMemoryDetailQuery,
    SubjektivMemoryListChangesResponse, SubjektivMemoryListQuery, SubjektivMemoryQueryResponse,
    SubjektivMemoryReadResponse, SubjektivResidentSurfaceResponse, SubjektivSubjectListQuery,
    SubjektivSubjectListResponse, SubjektivSubjectResponse, WorkerLaunchOptionsResponse,
    WorkspaceRuntimeDetail, WorkspaceRuntimeResource,
};
use ticket::{
    MarkdownText, NewTicket, NewTicketEvent, NewTicketRelation, Ticket, TicketBackend,
    TicketDependencyCheck, TicketDoctorReport, TicketError, TicketIdOrSlug, TicketIntakeSummary,
    TicketItemEdit, TicketListQuery, TicketListState, TicketRef, TicketRelation,
    TicketRelationKind, TicketRelationView, TicketStateChange, TicketStateSelector, TicketSummary,
};

use crate::{BackendApiClient, BackendWorkspaceClientError};

const DEFAULT_PRODUCT_LIST_LIMIT: usize = 1_000;
const UNSUPPORTED_TICKET_STATE_CHANGE: &str = "unsupported legacy Ticket state/close operation; use TicketBackend::update_case with caller-supplied content digest, case state, closure operation key, and replay key (CAS); case updates do not start or stop work";

/// Workspace-scoped Backend client for Ticket product state.
///
/// Construction requires both the selected Backend URL and Workspace identity.
/// Callers should derive these once from `Target::resolve()` and must not retry
/// failed requests against repository-local state.
#[derive(Debug, Clone)]
pub struct BackendWorkspaceProductClient {
    api: BackendApiClient,
    workspace_id: String,
}

impl BackendWorkspaceProductClient {
    pub fn new(
        base_url: impl Into<String>,
        workspace_id: impl Into<String>,
    ) -> Result<Self, BackendWorkspaceClientError> {
        let base_url = base_url.into();
        let api = BackendApiClient::from_stored_token(&base_url)?;
        let workspace_id = workspace_id.into();
        if workspace_id.trim().is_empty() {
            return Err(BackendWorkspaceClientError::InvalidTarget(
                "Backend Workspace identity must not be empty".into(),
            ));
        }
        Ok(Self { api, workspace_id })
    }

    #[cfg(test)]
    fn new_with_access_token(
        base_url: impl Into<String>,
        workspace_id: impl Into<String>,
        access_token: &str,
    ) -> Result<Self, BackendWorkspaceClientError> {
        let base_url = base_url.into();
        let api = BackendApiClient::from_access_token_for_test(&base_url, access_token)?;
        let workspace_id = workspace_id.into();
        if workspace_id.trim().is_empty() {
            return Err(BackendWorkspaceClientError::InvalidTarget(
                "Backend Workspace identity must not be empty".into(),
            ));
        }
        Ok(Self { api, workspace_id })
    }

    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    fn generated<T, F, Fut>(&self, operation: F) -> Result<T, BackendWorkspaceClientError>
    where
        F: FnOnce(
            server_api::ServerApiClient<crate::backend_workspace::ServerBearerAuthorizer>,
        ) -> Fut,
        Fut: std::future::Future<
                Output = Result<
                    T,
                    server_api::client_support::ClientError<server_api::RepositoryApiError>,
                >,
            >,
    {
        self.generated_normalized(operation, BackendWorkspaceClientError::ServerApi)
    }

    fn generated_normalized<T, E, F, Fut>(
        &self,
        operation: F,
        normalize: impl FnOnce(
            server_api::client_support::ClientError<E>,
        ) -> BackendWorkspaceClientError,
    ) -> Result<T, BackendWorkspaceClientError>
    where
        F: FnOnce(
            server_api::ServerApiClient<crate::backend_workspace::ServerBearerAuthorizer>,
        ) -> Fut,
        Fut: std::future::Future<Output = Result<T, server_api::client_support::ClientError<E>>>,
    {
        let client = crate::backend_workspace::server_api_client(&self.api)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| BackendWorkspaceClientError::InvalidTarget(error.to_string()))?;
        runtime.block_on(operation(client)).map_err(normalize)
    }

    pub fn read_ticket_link_summary(
        &self,
        reference: &str,
    ) -> Result<ticket::TicketLinkSummary, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let reference = reference.to_owned();
        self.generated(move |client| async move {
            client
                .ticket_link_summary_get(workspace_id, reference)
                .await
                .map(|response| response.0)
        })
    }

    pub fn list_workspace_tags(
        &self,
        request: &ticket::TagListRequest,
    ) -> Result<Vec<ticket::WorkspaceTag>, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let request = request.clone();
        self.generated(move |client| async move {
            client
                .workspace_ticket_tag_list(
                    workspace_id,
                    server_api::WorkspaceTicketTagListRequest(request),
                )
                .await
                .map(|response| response.0)
        })
    }

    pub fn mutate_workspace_tag(
        &self,
        request: &ticket::WorkspaceTagMutation,
    ) -> Result<ticket::WorkspaceTag, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let request = request.clone();
        self.generated(move |client| async move {
            client
                .workspace_ticket_tag_mutate(
                    workspace_id,
                    server_api::WorkspaceTicketTagMutationRequest(request),
                )
                .await
                .map(|response| response.0)
        })
    }

    pub fn set_ticket_tags(
        &self,
        id: &TicketIdOrSlug,
        request: &ticket::TicketTagSetRequest,
    ) -> Result<Vec<ticket::WorkspaceTag>, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(id);
        let request = request.clone();
        self.generated(move |client| async move {
            client
                .ticket_tags_set(workspace_id, id, server_api::TicketTagsSetRequest(request))
                .await
                .map(|response| response.0)
        })
    }

    pub fn list_tickets(
        &self,
        query: &TicketListQuery,
    ) -> Result<Vec<TicketSummary>, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let state = ticket_list_state_query(query);
        self.generated(move |client| async move {
            client
                .ticket_summary_search(
                    workspace_id,
                    server_api::TicketSummarySearchQuery {
                        state: Some(state),
                        limit: None,
                    },
                )
                .await
                .map(|response| response.0)
        })
    }

    pub fn show_ticket(&self, id: &TicketIdOrSlug) -> Result<Ticket, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(id);
        self.generated(move |client| async move {
            client
                .ticket_record_get(workspace_id, id)
                .await
                .map(|response| response.0)
        })
    }

    pub fn create_ticket(
        &self,
        input: &NewTicket,
    ) -> Result<TicketRef, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let input = input.clone();
        self.generated(move |client| async move {
            client
                .ticket_create_record(workspace_id, server_api::CreateTicketRecordRequest(input))
                .await
                .map(|response| response.0)
        })
    }

    pub fn add_ticket_event(
        &self,
        id: &TicketIdOrSlug,
        event: &NewTicketEvent,
    ) -> Result<(), BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(id);
        let event = event.clone();
        self.generated(move |client| async move {
            client
                .ticket_thread_event_add(
                    workspace_id,
                    id,
                    server_api::TicketThreadEventRequest(event),
                )
                .await
        })
    }

    pub fn set_ticket_workflow_state(
        &self,
        _id: &TicketIdOrSlug,
        _change: &TicketStateChange,
    ) -> Result<(), BackendWorkspaceClientError> {
        Err(BackendWorkspaceClientError::InvalidTarget(
            UNSUPPORTED_TICKET_STATE_CHANGE.into(),
        ))
    }

    pub fn close_ticket(
        &self,
        _id: &TicketIdOrSlug,
        _resolution: &MarkdownText,
    ) -> Result<(), BackendWorkspaceClientError> {
        Err(BackendWorkspaceClientError::InvalidTarget(
            UNSUPPORTED_TICKET_STATE_CHANGE.into(),
        ))
    }

    pub fn add_ticket_relation(
        &self,
        id: &TicketIdOrSlug,
        relation: &NewTicketRelation,
    ) -> Result<TicketRelation, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(id);
        let relation = relation.clone();
        self.generated(move |client| async move {
            client
                .ticket_relation_record(
                    workspace_id,
                    id,
                    server_api::CreateTicketRelationRequest(relation),
                )
                .await
                .map(|response| response.0)
        })
    }

    pub fn query_ticket_relations(
        &self,
        ticket: Option<&TicketIdOrSlug>,
        kind: Option<TicketRelationKind>,
    ) -> Result<Vec<TicketRelation>, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let ticket = ticket.cloned();
        self.generated(move |client| async move {
            client
                .ticket_relation_query(
                    workspace_id,
                    server_api::TicketRelationSearchRequest { ticket, kind },
                )
                .await
                .map(|response| response.0)
        })
    }

    pub fn ticket_doctor(&self) -> Result<TicketDoctorReport, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        self.generated(move |client| async move {
            client
                .ticket_doctor(workspace_id)
                .await
                .map(|response| response.0)
        })
    }

    pub fn list_runtimes(
        &self,
    ) -> Result<ListResponse<WorkspaceRuntimeResource>, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let response =
            self.generated(move |client| async move { client.runtime_list(workspace_id).await })?;
        Ok(ListResponse {
            workspace_id: response.workspace_id,
            limit: response.limit,
            items: response.items,
            source: response.source,
            diagnostics: response.diagnostics,
        })
    }

    pub fn runtime_detail(
        &self,
        runtime_id: &str,
    ) -> Result<WorkspaceRuntimeDetail, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let runtime_id = runtime_id.to_string();
        self.generated(move |client| async move {
            client.runtime_detail(workspace_id, runtime_id).await
        })
    }

    pub fn reveal_runtime_trust_key(
        &self,
        runtime_id: &str,
    ) -> Result<RuntimeTrustKeyRevealResponse, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let runtime_id = runtime_id.to_string();
        self.generated(move |client| async move {
            client
                .runtime_trust_key_reveal(workspace_id, runtime_id)
                .await
        })
    }

    pub fn revoke_runtime_trust_key(
        &self,
        runtime_id: &str,
        request: &RevokeRuntimeTrustKeyRequest,
    ) -> Result<WorkspaceRuntimeDetail, BackendWorkspaceClientError> {
        let client = crate::backend_workspace::server_api_client(&self.api)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| BackendWorkspaceClientError::InvalidTarget(error.to_string()))?;
        runtime
            .block_on(client.runtime_trust_key_revoke(
                self.workspace_id.clone(),
                runtime_id.to_string(),
                request.clone(),
            ))
            .map_err(BackendWorkspaceClientError::RuntimeManagementApi)
    }

    pub fn list_subjektiv_subjects(
        &self,
        limit: usize,
    ) -> Result<SubjektivSubjectListResponse, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        self.generated(move |client| async move {
            client
                .subjektiv_subject_list(
                    workspace_id,
                    SubjektivSubjectListQuery {
                        limit: Some(limit),
                        cursor: None,
                    },
                )
                .await
        })
    }

    pub fn subjektiv_subject(
        &self,
        subject_id: &str,
    ) -> Result<SubjektivSubjectResponse, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let subject_id = subject_id.to_string();
        self.generated(move |client| async move {
            client.subjektiv_subject_get(workspace_id, subject_id).await
        })
    }

    pub fn subjektiv_resident_surface(
        &self,
        subject_id: &str,
    ) -> Result<SubjektivResidentSurfaceResponse, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let subject_id = subject_id.to_string();
        self.generated(move |client| async move {
            client
                .subjektiv_resident_surface(workspace_id, subject_id)
                .await
        })
    }

    pub fn list_subjektiv_memories(
        &self,
        subject_id: &str,
        query: &SubjektivMemoryListQuery,
    ) -> Result<SubjektivMemoryQueryResponse, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let subject_id = subject_id.to_string();
        let query = query.clone();
        self.generated(move |client| async move {
            client
                .subjektiv_memory_list(workspace_id, subject_id, query)
                .await
        })
    }

    pub fn subjektiv_memory(
        &self,
        subject_id: &str,
        memory_id: &str,
        query: &SubjektivMemoryDetailQuery,
    ) -> Result<SubjektivMemoryReadResponse, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let subject_id = subject_id.to_string();
        let memory_id = memory_id.to_string();
        let query = query.clone();
        self.generated(move |client| async move {
            client
                .subjektiv_memory_detail(workspace_id, subject_id, memory_id, query)
                .await
        })
    }

    pub fn list_subjektiv_memory_changes(
        &self,
        subject_id: &str,
        memory_id: &str,
        query: &SubjektivMemoryChangesQuery,
    ) -> Result<SubjektivMemoryListChangesResponse, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let subject_id = subject_id.to_string();
        let memory_id = memory_id.to_string();
        let query = query.clone();
        self.generated(move |client| async move {
            client
                .subjektiv_memory_changes(workspace_id, subject_id, memory_id, query)
                .await
        })
    }

    pub fn launch_ticket_intake(
        &self,
        ticket_id: &str,
    ) -> Result<String, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let options: WorkerLaunchOptionsResponse = self.generated(move |client| async move {
            client.workspace_worker_launch_options(workspace_id).await
        })?;
        let runtime = options
            .runtimes
            .iter()
            .find(|runtime| runtime.worker_creation_available)
            .ok_or_else(|| {
                BackendWorkspaceClientError::InvalidTarget(
                    "Backend has no spawn-capable Runtime that supports a Workdir-less Intake Worker"
                        .to_string(),
                )
            })?;
        let request = CreateWorkspaceWorkerRequest {
            runtime_id: runtime.runtime_id.clone(),
            display_name: format!("intake-{ticket_id}"),
            singleton_key: None,
            profile: Some("builtin:intake".to_string()),
            initial_submit: vec![protocol::Segment::Text {
                content: format!("Please handle intake for Ticket {ticket_id}."),
            }],
            workdir_attachments: Vec::new(),
            feature_connections: Default::default(),
            control_operation_id: Some(uuid::Uuid::now_v7().to_string()),
            authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                assignment: None,
            },
        };
        let workspace_id = self.workspace_id.clone();
        let response: BrowserCreateWorkerResponse = self.generated_normalized(move |client| async move {
            client.workspace_worker_create(workspace_id, request).await
        }, BackendWorkspaceClientError::WorkerCreateApi)?;
        Ok(format!(
            "Started Intake Worker {}/{} for Ticket {ticket_id}",
            response.runtime_id, response.worker_id
        ))
    }

    pub fn start_workspace_orchestrator(&self) -> Result<String, BackendWorkspaceClientError> {
        let workspace_id = self.workspace_id.clone();
        let response: BrowserWorkspaceOrchestratorResponse =
            self.generated(move |client| async move {
                client.workspace_orchestrator_start(workspace_id).await
            })?;
        let worker = response.worker.ok_or_else(|| {
            BackendWorkspaceClientError::InvalidTarget(
                "Backend accepted the Orchestrator request without returning a Worker".to_string(),
            )
        })?;
        Ok(format!(
            "Workspace Orchestrator {} at {}/{}",
            response.disposition, worker.runtime_id, worker.worker_id
        ))
    }

    pub fn default_product_list_limit() -> usize {
        DEFAULT_PRODUCT_LIST_LIMIT
    }
}

impl TicketBackend for BackendWorkspaceProductClient {
    fn get_ticket_parent(&self, id: TicketIdOrSlug) -> ticket::Result<ticket::TicketParentLink> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(&id);
        self.generated(move |client| async move {
            client
                .ticket_parent_get(workspace_id, id)
                .await
                .map(|response| response.0)
        })
        .map_err(ticket_client_error)
    }
    fn set_ticket_parent(
        &self,
        id: TicketIdOrSlug,
        request: ticket::TicketParentSetRequest,
    ) -> ticket::Result<ticket::TicketParentLink> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(&id);
        self.generated(move |client| async move {
            client
                .ticket_parent_set(workspace_id, id, server_api::TicketParentRequest(request))
                .await
                .map(|response| response.link)
        })
        .map_err(ticket_client_error)
    }
    fn query_ticket_children(
        &self,
        id: TicketIdOrSlug,
        request: ticket::TicketChildrenRequest,
    ) -> ticket::Result<ticket::TicketChildrenPage> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(&id);
        self.generated(move |client| async move {
            client
                .ticket_children_query(workspace_id, id, server_api::TicketChildrenQuery(request))
                .await
                .map(|response| response.0)
        })
        .map_err(ticket_client_error)
    }
    fn edit_post_with_snapshots(
        &self,
        id: TicketIdOrSlug,
        edit: ticket::TicketPostEdit,
    ) -> ticket::Result<(Ticket, Ticket)> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(&id);
        self.generated(move |client| async move {
            client
                .ticket_record_post_edit(workspace_id, id, server_api::EditTicketPostRequest(edit))
                .await
                .map(|response| response.0)
        })
        .map_err(ticket_client_error)
    }

    fn list_workspace_tags(
        &self,
        request: ticket::TagListRequest,
    ) -> ticket::Result<Vec<ticket::WorkspaceTag>> {
        BackendWorkspaceProductClient::list_workspace_tags(self, &request)
            .map_err(ticket_client_error)
    }

    fn mutate_workspace_tag(
        &self,
        request: ticket::WorkspaceTagMutation,
    ) -> ticket::Result<ticket::WorkspaceTag> {
        BackendWorkspaceProductClient::mutate_workspace_tag(self, &request)
            .map_err(ticket_client_error)
    }

    fn set_ticket_tags(
        &self,
        id: TicketIdOrSlug,
        request: ticket::TicketTagSetRequest,
    ) -> ticket::Result<Vec<ticket::WorkspaceTag>> {
        BackendWorkspaceProductClient::set_ticket_tags(self, &id, &request)
            .map_err(ticket_client_error)
    }

    fn default_intake_ready_state_change_body(&self, from: &str) -> String {
        let workspace_id = self.workspace_id.clone();
        let from = from.to_string();
        self.generated(move |client| async move {
            client
                .ticket_default_intake_ready_body(
                    workspace_id,
                    server_api::DefaultIntakeReadyBodyRequest { from },
                )
                .await
                .map(|response| response.0)
        })
        .unwrap_or_else(|error| error.to_string())
    }

    fn list(&self, filter: TicketListQuery) -> ticket::Result<Vec<TicketSummary>> {
        self.list_tickets(&filter).map_err(ticket_client_error)
    }

    fn show(&self, id: TicketIdOrSlug) -> ticket::Result<Ticket> {
        self.show_ticket(&id).map_err(ticket_client_error)
    }

    fn create(&self, input: NewTicket) -> ticket::Result<TicketRef> {
        self.create_ticket(&input).map_err(ticket_client_error)
    }

    fn edit_item(&self, id: TicketIdOrSlug, edit: TicketItemEdit) -> ticket::Result<Ticket> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(&id);
        self.generated(move |client| async move {
            client
                .ticket_record_item_edit(
                    workspace_id,
                    id,
                    server_api::EditTicketRecordItemRequest(edit),
                )
                .await
                .map(|response| response.0)
        })
        .map_err(ticket_client_error)
    }

    fn dependency_check(&self, id: TicketIdOrSlug) -> ticket::Result<TicketDependencyCheck> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(&id);
        self.generated(move |client| async move {
            client
                .ticket_dependency_check(workspace_id, id)
                .await
                .map(|response| response.0)
        })
        .map_err(ticket_client_error)
    }

    fn add_event(&self, id: TicketIdOrSlug, event: NewTicketEvent) -> ticket::Result<()> {
        self.add_ticket_event(&id, &event)
            .map_err(ticket_client_error)
    }

    fn conversation_comment(
        &self,
        id: TicketIdOrSlug,
        comment: ticket::TicketConversationComment,
    ) -> ticket::Result<ticket::TicketConversationCommentReceipt> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(&id);
        self.generated(move |client| async move {
            client
                .ticket_conversation_comment(
                    workspace_id,
                    id,
                    server_api::TicketConversationCommentRequest {
                        operation_key: comment.operation_key,
                        body: comment.body.as_str().to_owned(),
                        mentions: comment.mentions,
                        reply_to: comment.reply_to,
                    },
                )
                .await
                .map(|response| response.0)
        })
        .map_err(ticket_client_error)
    }

    fn add_state_changed(
        &self,
        _id: TicketIdOrSlug,
        _change: TicketStateChange,
    ) -> ticket::Result<()> {
        Err(TicketError::Conflict(
            UNSUPPORTED_TICKET_STATE_CHANGE.into(),
        ))
    }

    fn add_intake_summary(
        &self,
        id: TicketIdOrSlug,
        summary: TicketIntakeSummary,
    ) -> ticket::Result<()> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(&id);
        self.generated(move |client| async move {
            client
                .ticket_intake_summary_add(
                    workspace_id,
                    id,
                    server_api::TicketIntakeSummaryRequest(summary),
                )
                .await
        })
        .map_err(ticket_client_error)
    }

    fn update_case(
        &self,
        ticket: &str,
        request: ticket::TicketCaseUpdate,
    ) -> ticket::Result<Ticket> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket.to_owned();
        // Actor identity belongs to authenticated Backend authority, not the caller.
        let request = server_api::TicketCaseUpdateRequest {
            expected_content_digest: request.expected_content_digest,
            expected_state: request.expected_state,
            expected_closure_operation_key: request.expected_closure_operation_key,
            operation_key: request.operation_key,
            action: request.action,
            explanation: request.explanation,
            references: request.references,
        };
        self.generated(move |client| async move {
            client
                .ticket_case_update(workspace_id.clone(), id.clone(), request)
                .await?;
            // The case endpoint returns only a summary. Fetch the authoritative
            // full record rather than fabricating body, events, or case history.
            client
                .ticket_record_get(workspace_id, id)
                .await
                .map(|response| response.0)
        })
        .map_err(ticket_client_error)
    }

    // Local TicketBackend requires these methods. Neither operation is exposed by the Workspace API.
    fn mark_ready(
        &self,
        _id: TicketIdOrSlug,
        _request: ticket::TicketMarkReady,
    ) -> ticket::Result<Ticket> {
        Err(TicketError::Conflict(
            "Unsupported Workspace Ticket operation".into(),
        ))
    }

    fn queue_ready(
        &self,
        _id: TicketIdOrSlug,
        _queued_by: &str,
    ) -> ticket::Result<ticket::TicketQueueOutcome> {
        Err(TicketError::Conflict(
            "Unsupported Workspace Ticket operation".into(),
        ))
    }

    fn add_ticket_relation(
        &self,
        id: TicketIdOrSlug,
        relation: NewTicketRelation,
    ) -> ticket::Result<TicketRelation> {
        BackendWorkspaceProductClient::add_ticket_relation(self, &id, &relation)
            .map_err(ticket_client_error)
    }

    fn remove_ticket_relation(
        &self,
        id: TicketIdOrSlug,
        kind: TicketRelationKind,
        target: TicketIdOrSlug,
    ) -> ticket::Result<TicketRelation> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(&id);
        let target = ticket_reference(&target);
        self.generated(move |client| async move {
            client
                .ticket_relation_remove(
                    workspace_id,
                    id,
                    server_api::TicketRelationRemoveRequest { kind, target },
                )
                .await
                .map(|response| response.0)
        })
        .map_err(ticket_client_error)
    }

    fn query_ticket_relations(
        &self,
        ticket: Option<TicketIdOrSlug>,
        kind: Option<TicketRelationKind>,
    ) -> ticket::Result<Vec<TicketRelation>> {
        BackendWorkspaceProductClient::query_ticket_relations(self, ticket.as_ref(), kind)
            .map_err(ticket_client_error)
    }

    fn relation_view(&self, id: TicketIdOrSlug) -> ticket::Result<TicketRelationView> {
        let workspace_id = self.workspace_id.clone();
        let id = ticket_reference(&id);
        self.generated(move |client| async move {
            client
                .ticket_relation_view(workspace_id, id)
                .await
                .map(|response| response.0)
        })
        .map_err(ticket_client_error)
    }

    fn doctor(&self) -> ticket::Result<TicketDoctorReport> {
        self.ticket_doctor().map_err(ticket_client_error)
    }
}
fn ticket_client_error(error: BackendWorkspaceClientError) -> TicketError {
    TicketError::BackendRequest(error.to_string())
}

fn ticket_reference(id: &TicketIdOrSlug) -> String {
    match id {
        TicketIdOrSlug::Id(id) => id.to_string(),
        TicketIdOrSlug::Slug(slug) | TicketIdOrSlug::Query(slug) => slug.clone(),
    }
}

fn ticket_list_state_query(query: &TicketListQuery) -> String {
    match &query.state {
        TicketStateSelector::Active => "active".to_string(),
        TicketStateSelector::All => "all".to_string(),
        TicketStateSelector::States(states) => states
            .iter()
            .copied()
            .map(TicketListState::as_str)
            .collect::<Vec<_>>()
            .join(","),
    }
}

#[cfg(test)]
fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(&mut encoded, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4_096];
        loop {
            let bytes = stream.read(&mut buffer).unwrap();
            assert_ne!(bytes, 0, "incomplete HTTP request");
            request.extend_from_slice(&buffer[..bytes]);
            if let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                let headers = std::str::from_utf8(&request[..header_end]).unwrap();
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if request.len() >= header_end + 4 + content_length {
                    return String::from_utf8(request).unwrap();
                }
            }
        }
    }

    fn one_response_server(
        status: &str,
        body: &str,
    ) -> (String, mpsc::Receiver<String>, thread::JoinHandle<()>) {
        response_with_media(status, "application/json", body)
    }

    #[test]
    fn intake_preflight_preserves_distinct_control_problems_on_the_same_status() {
        use server_api::control_failure::{RuntimeControlCause as Cause, control_problem};
        for cause in [Cause::AuthorizationFailed, Cause::WorkspaceBindingMismatch] {
            let problem = control_problem(cause).unwrap();
            let (base_url, _requests, handle) = response_with_media(
                "403 Forbidden",
                problem.content_type,
                std::str::from_utf8(&problem.body).unwrap(),
            );
            let client = BackendWorkspaceProductClient::new_with_access_token(
                base_url,
                "workspace-a",
                "private",
            )
            .unwrap();
            let error = client.launch_ticket_intake("T-1").unwrap_err();
            handle.join().unwrap();
            assert_eq!(
                error.to_string(),
                format!("HTTP 403: Runtime control: {}", cause.reason())
            );
        }
    }

    #[test]
    fn control_details_accept_only_the_two_public_representations() {
        use serde_json::json;
        use server_api::control_failure::{RuntimeControlCause as Cause, control_problem};
        let problem = control_problem(Cause::AuthorizationFailed).unwrap();
        let mut body: serde_json::Value = serde_json::from_slice(&problem.body).unwrap();
        for (details, valid) in [
            (json!({"cause":"authorization_failed"}), true),
            (json!({"authorization_failed":null}), false),
            (json!({"cause":{"authorization_failed":null}}), false),
            (json!(["authorization_failed", null, null]), false),
        ] {
            body["yoi_failure"]["details"] = details;
            let (base_url, _requests, handle) =
                response_with_media("403 Forbidden", problem.content_type, &body.to_string());
            let client = BackendWorkspaceProductClient::new_with_access_token(
                base_url,
                "workspace-a",
                "private",
            )
            .unwrap();
            let error = client.launch_ticket_intake("T-1").unwrap_err();
            handle.join().unwrap();
            assert_eq!(
                error
                    .to_string()
                    .contains("Runtime control: authorization_failed"),
                valid
            );
            if !valid {
                assert!(error.to_string().contains("malformed"));
            }
        }
    }

    #[test]
    fn browser_operator_denial_preserves_rejection_only_for_valid_wire_fields() {
        use protocol::session_failure::{SessionPrincipal, SessionRegistrationCause};
        use runtime_api::startup::*;
        use server_api::client_support::ClientError;
        let failure = WorkerCreateFailure::from_cause(
            StartupCause::Session(SessionRegistrationCause::denied(SessionPrincipal::Operator)),
            StartupOperationFacts {
                acceptance: CreationAcceptance::Rejected,
                execution: ExecutionOutcome::Unknown,
                finalize: None,
                backend_compensation: None,
                correlation: Some(StartupCorrelation::new("private").unwrap()),
            },
        )
        .unwrap();
        let problem = failure
            .problem(
                StartupBoundary::Browser,
                &SessionFailureVisibility {
                    can_view_cause: true,
                },
                "",
            )
            .unwrap();
        assert_eq!(problem.status, 403);
        for (key, valid) in [
            ("original", true),
            ("omit_finalize", true),
            ("nullable_persistence", true),
            ("/yoi_failure", true),
            ("/yoi_failure/context", true),
            ("/yoi_failure/details", false),
            ("/yoi_startup", false),
            ("principal", false),
            ("reason", false),
            ("required_operation", false),
            ("acceptance", false),
        ] {
            let mut body: serde_json::Value = serde_json::from_slice(problem.body()).unwrap();
            match key {
                "original" => {}
                "omit_finalize" => {
                    body["yoi_startup"]["operation"]
                        .as_object_mut()
                        .unwrap()
                        .remove("finalize")
                        .unwrap();
                }
                "nullable_persistence" => {
                    body["yoi_startup"]["backend_result_persistence"] = serde_json::Value::Null;
                }
                path if path.starts_with('/') => {
                    body.pointer_mut(path).unwrap()["x_optional"] = serde_json::json!("private");
                }
                key => {
                    let field = if key == "acceptance" {
                        &mut body["yoi_startup"]["operation"][key]
                    } else {
                        &mut body["yoi_failure"]["details"][key]
                    };
                    let label = field.as_str().unwrap().to_owned();
                    *field = serde_json::json!({(label):null});
                }
            }
            let (base_url, _requests, handle) =
                response_with_media("403 Forbidden", problem.content_type, &body.to_string());
            let client = BackendWorkspaceProductClient::new_with_access_token(
                base_url,
                "workspace-a",
                "private",
            )
            .unwrap();
            let request = CreateWorkspaceWorkerRequest {
                runtime_id: "embedded".into(),
                display_name: "fixture".into(),
                singleton_key: None,
                profile: None,
                initial_submit: vec![],
                workdir_attachments: vec![],
                feature_connections: Default::default(),
                control_operation_id: Some(uuid::Uuid::now_v7().to_string()),
                authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                    assignment: None,
                },
            };
            let error = client
                .generated_normalized(
                    move |api| async move {
                        api.workspace_worker_create("workspace-a".into(), request)
                            .await
                    },
                    BackendWorkspaceClientError::WorkerCreateApi,
                )
                .unwrap_err();
            handle.join().unwrap();
            assert!(!error.to_string().contains("private"));
            if valid {
                assert!(
                    error
                        .to_string()
                        .contains("session.record denied for operator")
                );
                assert!(
                    matches!(&error,BackendWorkspaceClientError::WorkerCreateApi(ClientError::Public{error,..}) if error.failure().unwrap().operation().acceptance == CreationAcceptance::Rejected)
                );
                let BackendWorkspaceClientError::WorkerCreateApi(response) = error else {
                    unreachable!()
                };
                assert!(
                    crate::backend_runtime::BackendRuntimeClientError::WorkerCreateApi(response)
                        .is_worker_create_rejected()
                );
            } else {
                assert!(matches!(
                    error,
                    BackendWorkspaceClientError::WorkerCreateApi(ClientError::Failure(_))
                ));
                assert!(error.to_string().contains("malformed"));
            }
        }
    }
    // Connect the CLI TicketBackend adapter (including the shared dashboard
    // list method) to the generated HTTP codec. Only the remote response is substituted.
    #[test]
    fn ticket_list_distinguishes_closed_rejections_without_echoing_received_text() {
        let auth = r#"{"error":"Unauthorized","message":"authentication required"}"#;
        let host = r#"{"error":"Unauthorized","message":"private","authorization":{"classification":"denied","reason":"replay","verification":"request_verified","request_ref":"01968f08-2122-7000-8000-000000000001"}}"#;
        let contradictory = host.replace("replay", "invalid_signature");
        let signature = contradictory.replace("request_verified", "unverified");
        let expired = host
            .replace("replay", "expired")
            .replace("request_verified", "signature_verified");
        let denied = host
            .replace("Unauthorized", "Host authorization failed")
            .replace("replay", "host_authorization_denied");
        let object_reason = host.replace(r#""replay""#, r#"{"replay":null}"#);
        let object_stage = host.replace(r#""request_verified""#, r#"{"request_verified":null}"#);
        let object_class = denied.replace(r#""denied""#, r#"{"denied":null}"#);
        let domain = r#"{"error":"Forbidden","message":"private","diagnostics":[{"code":"host_authorization_denied","severity":"error","message":"private"}]}"#;
        let invalid_severity =
            domain.replace(r#""severity":"error""#, r#""severity":{"error":null}"#);
        let warning = domain.replace(r#""severity":"error""#, r#""severity":"warning""#);
        let inconsistent = host.replace("request_verified", "unverified");
        let json = "application/json; charset=utf-8";
        for (status, media, body, expected) in [
            ("401 Unauthorized", json, auth, "yoi login"),
            (
                "401 Unauthorized",
                json,
                object_reason.as_str(),
                "malformed",
            ),
            ("401 Unauthorized", json, object_stage.as_str(), "malformed"),
            ("403 Forbidden", json, object_class.as_str(), "malformed"),
            (
                "403 Forbidden",
                json,
                domain,
                "HTTP 403: host_authorization_denied",
            ),
            (
                "403 Forbidden",
                json,
                invalid_severity.as_str(),
                "malformed",
            ),
            ("403 Forbidden", json, warning.as_str(), "cause unverified"),
            (
                "401 Unauthorized",
                "application/json; charset=utf-8, text/html",
                auth,
                "unsupported",
            ),
            (
                "401 Unauthorized",
                "application/json; charset=",
                auth,
                "unsupported",
            ),
            (
                "401 Unauthorized",
                json,
                r#"[null,null,"Unauthorized","authentication required",[],null]"#,
                "malformed",
            ),
            (
                "403 Forbidden",
                json,
                r#"[null,null,"Forbidden","Workspace membership required",[],null]"#,
                "malformed",
            ),
            (
                "401 Unauthorized",
                json,
                r#"{"error":"Unauthorized","message":"private","authorization":["denied","replay","request_verified","01968f08-2122-7000-8000-000000000001"]}"#,
                "malformed",
            ),
            (
                "401 Unauthorized",
                json,
                contradictory.as_str(),
                "cause unverified",
            ),
            (
                "401 Unauthorized",
                json,
                signature.as_str(),
                "invalid_signature (unverified)",
            ),
            (
                "401 Unauthorized",
                json,
                expired.as_str(),
                "expired (signature_verified)",
            ),
            (
                "403 Forbidden",
                json,
                denied.as_str(),
                "host_authorization_denied (request_verified)",
            ),
            ("403 Forbidden", json, host, "cause unverified"),
            (
                "401 Unauthorized",
                json,
                host,
                "replay (request_verified), request 01968f08-2122-7000-8000-000000000001",
            ),
            (
                "401 Unauthorized",
                json,
                inconsistent.as_str(),
                "cause unverified",
            ),
            ("401 Unauthorized", "text/html", auth, "unsupported"),
            (
                "401 Unauthorized",
                "application/problem+json",
                auth,
                "unsupported",
            ),
            (
                "401 Unauthorized",
                "application/json\r\nContent-Type: text/html",
                auth,
                "more than once",
            ),
            ("403 Forbidden", json, auth, "cause unverified"),
            (
                "403 Forbidden",
                json,
                r#"{"error":"Forbidden","message":"Workspace membership required"}"#,
                "membership required",
            ),
            (
                "403 Forbidden",
                json,
                r#"{"error":"Forbidden","message":"Workspace settings require the owner account"}"#,
                "owner required",
            ),
            (
                "403 Forbidden",
                json,
                r#"{"error":"Forbidden","message":"private"}"#,
                "cause unverified",
            ),
        ] {
            let (base_url, _requests, handle) = response_with_media(status, media, body);
            let client = BackendWorkspaceProductClient::new_with_access_token(
                base_url,
                "workspace-a",
                "private",
            )
            .unwrap();
            let text = TicketBackend::list(&client, TicketListQuery::active())
                .unwrap_err()
                .to_string();
            handle.join().unwrap();
            assert!(text.contains(&status[..3]) && text.contains(expected));
            assert_eq!(text.contains("login"), expected == "yoi login");
            if matches!(expected, "cause unverified" | "malformed") {
                assert!(!text.contains("01968f08") && !text.contains("request_verified"));
            }
            assert!(!text.contains("private") && !text.contains("SQLite"));
        }
    }

    fn response_with_media(
        status: &str,
        media: &str,
        body: &str,
    ) -> (String, mpsc::Receiver<String>, thread::JoinHandle<()>) {
        let media = media.to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let status = status.to_string();
        let body = body.to_string();
        let (sender, receiver) = mpsc::channel();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            sender.send(read_http_request(&mut stream)).unwrap();
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: {media}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        (format!("http://{address}"), receiver, handle)
    }

    fn response_sequence_server(
        responses: Vec<(&str, &str)>,
    ) -> (String, mpsc::Receiver<String>, thread::JoinHandle<()>) {
        let responses = responses
            .into_iter()
            .map(|(status, body)| (status.to_owned(), body.to_owned()))
            .collect::<Vec<_>>();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::channel();
        let handle = thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                sender.send(read_http_request(&mut stream)).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (format!("http://{address}"), receiver, handle)
    }

    #[test]
    fn post_edit_uses_native_patch_and_returns_server_snapshots_without_reread() {
        let temp = tempfile::tempdir().unwrap();
        let backend =
            ticket::SqliteTicketBackend::open(temp.path().join("fixture.db"), "workspace-a")
                .unwrap();
        let mut input = NewTicket::new("Post snapshots");
        input.body = MarkdownText::new("Original requirements");
        let reference = backend.create(input).unwrap();
        let original = backend.show(reference.id.clone().into()).unwrap();
        let edit = ticket::TicketPostEdit {
            event_ref: original.events[0].event_ref.clone(),
            expected_body: original.document.body.clone(),
            body: MarkdownText::new("Changed requirements"),
            author: "authenticated-editor".into(),
        };
        let expected = backend
            .edit_post_with_snapshots(reference.id.into(), edit.clone())
            .unwrap();
        let body = serde_json::to_string(&expected).unwrap();
        let (url, requests, server) = one_response_server("200 OK", &body);
        let client =
            BackendWorkspaceProductClient::new_with_access_token(url, "workspace-a", "token")
                .unwrap();
        let actual = TicketBackend::edit_post_with_snapshots(
            &client,
            TicketIdOrSlug::Query("T-123".into()),
            edit.clone(),
        )
        .unwrap();
        assert_eq!(actual, expected);
        let request = requests.recv().unwrap();
        assert!(request.starts_with("PATCH /api/w/workspace-a/tickets/T-123/posts HTTP/1.1\r\n"));
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            serde_json::from_str::<ticket::TicketPostEdit>(body).unwrap(),
            edit
        );
        server.join().unwrap();
    }

    #[test]
    fn legacy_state_and_close_calls_require_explicit_case_cas_without_http() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let client = BackendWorkspaceProductClient::new_with_access_token(
            format!("http://{}", listener.local_addr().unwrap()),
            "workspace-a",
            "token",
        )
        .unwrap();
        let id = TicketIdOrSlug::Query("T-739".into());
        let change = TicketStateChange::new("open", "closed", "Judgment", "Explanation");
        let errors = [
            client
                .set_ticket_workflow_state(&id, &change)
                .unwrap_err()
                .to_string(),
            client
                .close_ticket(&id, &MarkdownText::new("Withdrawn"))
                .unwrap_err()
                .to_string(),
            TicketBackend::add_state_changed(&client, id, change)
                .unwrap_err()
                .to_string(),
        ];
        for error in errors {
            assert!(
                error.contains("unsupported legacy Ticket state/close operation"),
                "{error}"
            );
            assert!(error.contains("TicketBackend::update_case"), "{error}");
            assert!(error.contains("caller-supplied"), "{error}");
            assert!(error.contains("CAS"), "{error}");
        }
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn serialized_update_case_forwards_tagged_actions_and_returns_full_backend_record() {
        for action in [
            serde_json::json!({"action": "close", "reason": "completed"}),
            serde_json::json!({"action": "close", "reason": {"other": "Custom judgment"}}),
            serde_json::json!({"action": "correct_closure", "reason": "duplicate"}),
            serde_json::json!({"action": "reopen"}),
        ] {
            // SQLite only supplies hermetic response fixtures, never a client fallback.
            let temp = tempfile::tempdir().unwrap();
            let backend =
                ticket::SqliteTicketBackend::open(temp.path().join("fixture.db"), "workspace-a")
                    .unwrap();
            let mut input = NewTicket::new("Full case record");
            input.body = MarkdownText::new("Full body absent from the endpoint summary");
            let reference = backend.create(input).unwrap();
            let tag = backend
                .mutate_workspace_tag(ticket::WorkspaceTagMutation {
                    operation_key: "classify-create".into(),
                    action: ticket::WorkspaceTagAction::Create {
                        name: "closed".into(),
                    },
                })
                .unwrap();
            backend
                .set_ticket_tags(
                    reference.id.clone().into(),
                    ticket::TicketTagSetRequest {
                        operation_key: "classify-set".into(),
                        expected_tag_ids: Vec::new(),
                        tag_ids: vec![tag.id.clone()],
                    },
                )
                .unwrap();
            let mut snapshot = backend.show(reference.id.clone().into()).unwrap();
            if action["action"] != "close" {
                snapshot = backend
                    .update_case(
                        &reference.id,
                        ticket::TicketCaseUpdate {
                            expected_content_digest: ticket::ticket_content_digest(&snapshot),
                            expected_state: ticket::TicketState::Open,
                            expected_closure_operation_key: None,
                            operation_key: "initial-close".into(),
                            action: ticket::TicketCaseAction::Close {
                                reason: ticket::TicketClosureReason::Unknown,
                            },
                            explanation: "Initial judgment".into(),
                            references: Vec::new(),
                            author: Some("authenticated-actor".into()),
                        },
                    )
                    .unwrap();
            }
            let expected_request = serde_json::json!({
                "expected_content_digest": ticket::ticket_content_digest(&snapshot),
                "expected_state": snapshot.meta.workflow_state.as_str(),
                "expected_closure_operation_key": snapshot.closure_operation_key,
                "operation_key": "caller-case-key",
                "action": action,
                "explanation": "Caller judgment, not work progress",
                "references": [{"kind": "ticket", "target": "T-738"}],
            });
            let mut domain_request = expected_request.clone();
            domain_request["author"] = serde_json::json!("caller-cannot-impersonate");
            let operation =
                serde_json::from_value::<ticket::TicketBackendOperation>(serde_json::json!({
                    "operation": "update_case",
                    "ticket": reference.id,
                    "request": domain_request,
                }))
                .unwrap();
            let mut fixture_request: ticket::TicketCaseUpdate =
                serde_json::from_value(expected_request.clone()).unwrap();
            fixture_request.author = Some("authenticated-actor".into());
            let expected = backend.update_case(&reference.id, fixture_request).unwrap();
            let summary =
                serde_json::to_string(&backend.list(TicketListQuery::all()).unwrap()[0]).unwrap();
            let full_record = serde_json::to_string(&expected).unwrap();
            let (base_url, requests, handle) =
                response_sequence_server(vec![("200 OK", &summary), ("200 OK", &full_record)]);
            let client = BackendWorkspaceProductClient::new_with_access_token(
                base_url,
                "workspace-a",
                "test-token",
            )
            .unwrap();
            let result = ticket::execute_ticket_backend_operation(&client, operation).unwrap();
            let ticket::TicketBackendOperationResult::Ticket(actual) = result else {
                panic!("case operation must return a full Ticket");
            };
            assert_eq!(actual, expected);
            assert_eq!(actual.tags, vec![tag]);
            assert!(!actual.case_history.is_empty());
            assert_eq!(actual.closure_operation_key, expected.closure_operation_key);
            let post = requests.recv().unwrap();
            assert!(
                post.starts_with(&format!(
                    "POST /workspaces/workspace-a/tickets/{}/case ",
                    reference.id,
                )),
                "{post}"
            );
            assert!(
                post.contains("authorization: Bearer test-token\r\n"),
                "{post}"
            );
            let body: serde_json::Value =
                serde_json::from_str(post.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            assert_eq!(body, expected_request);
            assert!(body.get("author").is_none());
            assert!(requests.recv().unwrap().starts_with(&format!(
                "GET /api/w/workspace-a/tickets/{}/record ",
                reference.id,
            )));
            handle.join().unwrap();
        }
    }

    #[test]
    fn classification_client_uses_scoped_routes_and_preserves_cas_and_replay_input() {
        let tag = serde_json::json!({"workspace_id":"workspace-a", "id":"tag-a", "name":"Ready", "last_operation_key":"create-1", "deleted":false});
        let single = tag.to_string();
        let list = serde_json::json!([tag]).to_string();
        let (base_url, requests, handle) = response_sequence_server(vec![
            ("200 OK", &list),
            ("200 OK", &single),
            ("200 OK", &list),
        ]);
        let client = BackendWorkspaceProductClient::new_with_access_token(
            base_url,
            "workspace-a",
            "test-token",
        )
        .unwrap();
        let listed = client
            .list_workspace_tags(&ticket::TagListRequest {
                after: Some("tag-0".into()),
                limit: Some(7),
            })
            .unwrap();
        assert_eq!(listed[0].id, "tag-a");
        let request = requests.recv().unwrap();
        assert!(
            request.starts_with("GET /api/w/workspace-a/ticket-tags?"),
            "{request}"
        );
        assert!(
            request.contains("after=tag-0") && request.contains("limit=7"),
            "{request}"
        );
        assert!(
            request
                .to_lowercase()
                .contains("authorization: bearer test-token")
        );
        let mutation = ticket::WorkspaceTagMutation {
            operation_key: "rename-1".into(),
            action: ticket::WorkspaceTagAction::Rename {
                tag_id: "tag-a".into(),
                expected_last_operation_key: "create-1".into(),
                name: "New".into(),
            },
        };
        TicketBackend::mutate_workspace_tag(&client, mutation.clone()).unwrap();
        let request = requests.recv().unwrap();
        assert!(
            request.starts_with("POST /api/w/workspace-a/ticket-tags "),
            "{request}"
        );
        let body: serde_json::Value =
            serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body, serde_json::json!(mutation));
        let set = ticket::TicketTagSetRequest {
            operation_key: "set-1".into(),
            expected_tag_ids: vec!["tag-old".into()],
            tag_ids: vec!["tag-a".into(), "tag-b".into()],
        };
        let receipt =
            TicketBackend::set_ticket_tags(&client, TicketIdOrSlug::from("T-740"), set.clone())
                .unwrap();
        assert_eq!(receipt[0].name, "Ready");
        let request = requests.recv().unwrap();
        assert!(
            request.starts_with("PUT /api/w/workspace-a/tickets/T-740/tags "),
            "{request}"
        );
        let body: serde_json::Value =
            serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body, serde_json::json!(set));
        handle.join().unwrap();
    }

    #[test]
    fn classification_client_returns_backend_denials_without_local_fallback() {
        for status in ["403 Forbidden", "409 Conflict"] {
            let (base_url, requests, handle) = one_response_server(
                status,
                r#"{"error":"ticket_conflict","message":"stale or unauthorized","diagnostics":[]}"#,
            );
            let client = BackendWorkspaceProductClient::new_with_access_token(
                base_url,
                "workspace-a",
                "token",
            )
            .unwrap();
            let result = client.set_ticket_tags(
                &TicketIdOrSlug::from("T-740"),
                &ticket::TicketTagSetRequest {
                    operation_key: "retry-key".into(),
                    expected_tag_ids: vec![],
                    tag_ids: vec!["tag-a".into()],
                },
            );
            assert!(result.is_err());
            assert!(
                requests
                    .recv()
                    .unwrap()
                    .starts_with("PUT /api/w/workspace-a/tickets/T-740/tags ")
            );
            handle.join().unwrap();
        }
    }

    fn case_request() -> ticket::TicketCaseUpdate {
        ticket::TicketCaseUpdate {
            operation_key: "caller-case-key".into(),
            expected_content_digest: "caller-content-digest".into(),
            expected_state: ticket::TicketState::Closed,
            expected_closure_operation_key: Some("last-close-key".into()),
            action: ticket::TicketCaseAction::Reopen,
            explanation: "Caller reopening judgment".into(),
            references: Vec::new(),
            author: None,
        }
    }

    #[test]
    fn case_update_rejection_preserves_caller_cas_without_local_fallback() {
        for (status, body, expected_error) in [
            (
                "409 Conflict",
                r#"{"error":"ticket_conflict","message":"stale content","diagnostics":[]}"#,
                "409",
            ),
            (
                "403 Forbidden",
                r#"{"error":"forbidden","message":"not authorized","diagnostics":[]}"#,
                "403",
            ),
        ] {
            let (base_url, requests, handle) = one_response_server(status, body);
            let client = BackendWorkspaceProductClient::new_with_access_token(
                base_url,
                "workspace-a",
                "test-token",
            )
            .unwrap();
            let error = TicketBackend::update_case(&client, "T-739", case_request()).unwrap_err();
            assert!(
                error.to_string().contains(expected_error),
                "{error}; response {status}: {body}"
            );
            let request = requests.recv().unwrap();
            assert!(
                request.starts_with("POST /workspaces/workspace-a/tickets/T-739/case "),
                "{request}"
            );
            let body: serde_json::Value =
                serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            assert_eq!(body["expected_content_digest"], "caller-content-digest");
            assert_eq!(body["expected_state"], "closed");
            assert_eq!(body["expected_closure_operation_key"], "last-close-key");
            assert_eq!(body["operation_key"], "caller-case-key");
            assert_eq!(body["action"], serde_json::json!({"action": "reopen"}));
            assert!(!error.to_string().contains("test-token"));
            handle.join().unwrap();
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn successful_case_update_with_failed_show_does_not_fabricate_full_ticket() {
        let temp = tempfile::tempdir().unwrap();
        let backend =
            ticket::SqliteTicketBackend::open(temp.path().join("fixture.db"), "workspace-a")
                .unwrap();
        let reference = backend.create(NewTicket::new("Summary only")).unwrap();
        let summary =
            serde_json::to_string(&backend.list(TicketListQuery::all()).unwrap()[0]).unwrap();
        let (base_url, requests, handle) = response_sequence_server(vec![
            ("200 OK", &summary),
            (
                "404 Not Found",
                r#"{"error":"ticket_not_found","message":"full record unavailable","diagnostics":[]}"#,
            ),
        ]);
        let client = BackendWorkspaceProductClient::new_with_access_token(
            base_url,
            "workspace-a",
            "test-token",
        )
        .unwrap();
        let error = TicketBackend::update_case(&client, &reference.id, case_request()).unwrap_err();
        assert!(error.to_string().contains("404"), "{error}");
        assert!(requests.recv().unwrap().starts_with("POST /workspaces/"));
        assert!(requests.recv().unwrap().starts_with("GET /api/w/"));
        handle.join().unwrap();
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn subjektiv_memory_list_encodes_typed_filters_as_bounded_query_scalars() {
        let (base_url, request, handle) =
            one_response_server("200 OK", r#"{"items":[],"has_more":false}"#);
        let client = BackendWorkspaceProductClient::new_with_access_token(
            base_url,
            "workspace-a",
            "test-backend-token",
        )
        .unwrap();

        let response = client
            .list_subjektiv_memories(
                "subject/a",
                &SubjektivMemoryListQuery {
                    query: Some("stable cursor".to_string()),
                    kinds: None,
                    states: Some(vec![
                        server_api::SubjektivMemoryState::Active,
                        server_api::SubjektivMemoryState::Resolved,
                    ]),
                    limit: Some(25),
                    cursor: None,
                },
            )
            .unwrap();

        assert!(response.items.is_empty());
        let request = request.recv().unwrap();
        assert!(
            request.starts_with("GET /api/w/workspace-a/subjektiv/subjects/subject%2Fa/memories?")
        );
        assert!(request.contains("query=stable+cursor"));
        assert!(request.contains("states=active%2Cresolved"));
        assert!(request.contains("limit=25"));
        assert!(request.contains("authorization: Bearer test-backend-token\r\n"));
        handle.join().unwrap();
    }

    #[test]
    fn backend_failure_is_returned_without_local_fallback() {
        let (base_url, request, handle) =
            one_response_server("403 Forbidden", "test-backend-token");
        let client = BackendWorkspaceProductClient::new_with_access_token(
            base_url,
            "workspace-a",
            "test-backend-token",
        )
        .unwrap();

        let error = client.read_ticket_link_summary("T-1").unwrap_err();

        assert!(error.to_string().contains("403"));
        assert!(!error.to_string().contains("test-backend-token"));
        assert!(
            request
                .recv()
                .unwrap()
                .starts_with("GET /api/w/workspace-a/tickets/T-1/link-summary ")
        );
        handle.join().unwrap();
    }

    #[test]
    fn ticket_relation_query_uses_workspace_scoped_backend_route() {
        let (base_url, request, handle) = one_response_server("200 OK", "[]");
        let client = BackendWorkspaceProductClient::new_with_access_token(
            base_url,
            "workspace-a",
            "test-backend-token",
        )
        .unwrap();

        let relations = client
            .query_ticket_relations(
                Some(&TicketIdOrSlug::Query("T-1".to_string())),
                Some(TicketRelationKind::Related),
            )
            .unwrap();

        assert!(relations.is_empty());
        let request = request.recv().unwrap();
        assert!(request.starts_with("POST /api/w/workspace-a/tickets/relations/search "));
        assert!(request.contains("\"ticket\":{\"Query\":\"T-1\"}"));
        handle.join().unwrap();
    }

    #[test]
    fn ticket_intake_launch_uses_backend_options_and_workspace_worker_route() {
        let (base_url, requests, handle) = response_sequence_server(vec![
            (
                "200 OK",
                r#"{"workspace_id":"workspace-a","runtimes":[{"runtime_id":"embedded","display_name":"Embedded","built_in":true,"worker_creation_available":true,"supports_workdir_attachments":false,"status":"connected","diagnostics":[]}],"default_profile":null,"profiles":[],"repositories":[],"working_directories":[],"diagnostics":[]}"#,
            ),
            (
                "200 OK",
                r#"{"workspace_id":"workspace-a","runtime_id":"embedded","worker_id":"worker-1","console_href":"/w/workspace-a/workers/worker-1","worker":{"runtime_id":"embedded","worker_id":"worker-1","host_id":"embedded","display_name":"Intake","label":"worker-1","profile":"builtin:intake","singleton_key":null,"tags":[],"workspace":{"visibility":"workspace","identity":"workspace-a","workspace_id":"workspace-a"},"state":"idle","last_seen_at":null,"pinned":false,"retention_state":"active","implementation":{"kind":"runtime","display_hint":"Runtime Worker"},"diagnostics":[]},"diagnostics":[]}"#,
            ),
        ]);
        let client = BackendWorkspaceProductClient::new_with_access_token(
            base_url,
            "workspace-a",
            "test-backend-token",
        )
        .unwrap();

        let status = client.launch_ticket_intake("T-1").unwrap();

        assert!(status.contains("embedded/worker-1"));
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with("GET /api/w/workspace-a/workers/launch-options ")
        );
        let create_request = requests.recv().unwrap();
        assert!(create_request.starts_with("POST /api/w/workspace-a/workers "));
        assert!(create_request.contains("\"profile\":\"builtin:intake\""));
        assert!(create_request.contains("Ticket T-1"));
        let body: serde_json::Value =
            serde_json::from_str(create_request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(
            body["authorization"],
            serde_json::json!({"kind":"assignment", "assignment":null})
        );
        assert!(uuid::Uuid::parse_str(body["control_operation_id"].as_str().unwrap()).is_ok());
        assert!(body.get("execution_grant").is_none());
        handle.join().unwrap();
    }

    #[test]
    fn workspace_orchestrator_launch_uses_scoped_backend_route() {
        let body = r#"{"workspace_id":"workspace-a","online":true,"disposition":"created","worker":{"runtime_id":"embedded","worker_id":"worker-2","host_id":"embedded","display_name":"Orchestrator","label":"worker-2","profile":"builtin:orchestrator","singleton_key":"workspace-orchestrator","tags":[],"workspace":{"visibility":"workspace","identity":"workspace-a","workspace_id":"workspace-a"},"state":"idle","last_seen_at":null,"pinned":true,"retention_state":"active","implementation":{"kind":"runtime","display_hint":"Runtime Worker"},"diagnostics":[]},"diagnostics":[]}"#;
        let (base_url, request, handle) = one_response_server("200 OK", body);
        let client = BackendWorkspaceProductClient::new_with_access_token(
            base_url,
            "workspace-a",
            "test-backend-token",
        )
        .unwrap();

        let status = client.start_workspace_orchestrator().unwrap();

        assert!(status.contains("created at embedded/worker-2"));
        assert!(
            request
                .recv()
                .unwrap()
                .starts_with("POST /api/w/workspace-a/orchestrator ")
        );
        handle.join().unwrap();
    }

    #[test]
    fn product_client_requires_workspace_identity() {
        let error = BackendWorkspaceProductClient::new_with_access_token(
            "http://127.0.0.1:8787",
            "",
            "test-backend-token",
        )
        .unwrap_err();
        assert!(error.to_string().contains("Workspace identity"));
    }

    #[test]
    fn ticket_state_query_preserves_local_filter_semantics() {
        assert_eq!(
            ticket_list_state_query(&TicketListQuery::active()),
            "active"
        );
        assert_eq!(ticket_list_state_query(&TicketListQuery::all()), "all");
        assert_eq!(
            ticket_list_state_query(&TicketListQuery {
                state: TicketStateSelector::States(
                    [TicketListState::Open, TicketListState::Closed]
                        .into_iter()
                        .collect(),
                ),
            }),
            "open,closed"
        );
    }

    #[test]
    fn ticket_references_are_path_encoded() {
        assert_eq!(encode_path_segment("T-1/a"), "T-1%2Fa");
    }
}
