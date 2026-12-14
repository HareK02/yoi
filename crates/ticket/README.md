# ticket

Handles Ticket requirements, states, relations, audit events, and per-Workspace SQLite persistence.
Does not search Repository documents or handle Git integration.

## Main entry points

- [`TicketBackend`], [`SqliteTicketBackend`]: operation boundary and persistence
- [`TicketBackend::update_case`]: reasoned close, reopen, and closure correction
- [`ticket_content_digest`]: requirement-content comparison condition
- [`tool`]: Worker-facing operation definitions

## Posts and creation metadata

The initial body is a real `Comment` in `typed_ticket_events`, with the same author,
creation time, persisted `event_ref`, and edit metadata as later comments.
`Ticket.document.body` is a derived convenience, not another storage authority.
`TicketMeta.created_at` and optional `created_by` belong to the Ticket itself;
unknown legacy authors remain unknown.

`TicketBackend::edit_post_with_snapshots` edits a comment by its persisted identity
and exact expected body, returning the before/after Ticket snapshots atomically for
host audit and initial-post rescope handling. The host must supply the authenticated
editor, rather than trusting an author from Web input. Discussion edits require the
original stable author in the write transaction, including no-ops. User/Subject
conversation identities are distinct from Worker provenance; initial requirements
retain separate Host authoring permissions. Original post author and time are retained;
`edited_at` and `edited_by` record the edit. System events/judgments
are not editable posts. `edit_item_with_snapshots` still supports title/target and
initial-body authoring, without generating a discussion message.

Transport operation `TicketBackendOperation::EditPost { id, edit }` returns
`TicketBackendOperationResult::TicketSnapshots { previous, current }` by calling
that atomic snapshot method. The native `TicketEditPost` tool accepts `ticket`,
`event_ref`, `expected_body`, and `body`; it does not accept an author. Its standalone
actor default must be replaced with the authenticated caller by Workspace hosts.
Generic Show always returns `initial_post`, even when the recent-event window omits
it, using the same post identity/authorship/edit metadata projection as discussion
entries. Truncated bodies are marked and must not be used as exact edit observations.

Component migration 12 appends to the retained 10/11 migration history. It reserves
SQL event index `-1` for the initial comment and leaves all prior event indices,
references, attributes, and evidence unchanged. Create/item_edit records are archived
in place (`archived = 1`) outside `Ticket.events`, not deleted. New creates insert
only the real initial comment; new item edits do not append events. Existing posts
retain their published identity: a stored `event_id`, otherwise the old zero-based
`sequence:<ordinal>` computed before inserting or hiding rows. Duplicate identities
abort migration rather than being silently changed. `event_ref` is persisted and
must not subsequently be recomputed from display position; existing attributes are
not overwritten. Initial edit metadata comes only from the last known body-edit
record (`changes` includes `body`), never a later title-only edit. Missing or empty
creator identities remain explicitly nullable, not inferred from later editors.
The frozen fixture schemas remain unchanged; fresh creation
installs the current schema directly.

## Related Workers

[`TicketRelatedWorkerRecord`] is append-only participation evidence, not responsibility
or execution authority. It retains stable Runtime/Worker identifiers without a registry
foreign key or live lookup. The Host authenticates and authorizes the Ticket before
calling storage, including on exact replay. Historical participation retains the
Runtime and Worker, actor, and time without restoring a role or granting authority.

## Conversation

New requests, continuations and replies use `TicketConversationComment` with stable
User/Subject authors and typed mentions.
Conversation membership creates neither work obligations nor execution/resource
authority. The Host still authenticates authors, authorizes Ticket/recipient access,
and owns delivery. Store component tests do not substitute for those checks.

Component 20 removes the old single-assignee and self-reported handling history,
including dedicated input snapshots, tracking receipts and the assignee field.
It preserves ordinary posts, replies, mentions, their replay inputs, and the current
text and event references of previously converted comments. No migration emits a
new request or delivery. Explicit Worker additions retain exact replay; historical
participation uses independent record IDs.

`TicketBackend::queue_ready` / `TicketBackendOperation::QueueReady` and the legacy
`TicketQueue` tool reject new admission without modifying the Ticket or creating
notification sources. QueueReady has no keyed receipt to replay. Old queued metadata
and routing events are inert history, not a source of new work.
Dependency checks remain read-only context, not queue admission authority. Their
historical DTO retains `queue_guard` and `queue_tickets`, but eligibility is always
false with an explicit retirement reason/blocker and the candidate list is empty.
Dependency blockers remain available separately and within the guard's context;
case state and overlays cannot revive queue admission.

Fresh standalone stores and Workspace hosts use the same
`migrate_sqlite_ticket_schema_in_transaction(&Connection)` startup
composition; the host owns its surrounding transaction, authentication, live Subject
body bindings, delivery/start fences, and notification routing. Request paths only
verify the owning schema and never install a host-dependent fixture or fallback.

Retained host startup migrations must instead call
`migrate_historical_sqlite_ticket_schema_in_transaction(&Connection, HistoricalTicketSchemaTarget)`
with an explicit supported historical boundary. This
bounded API shares the latest composer's migration engine; it cannot select arbitrary
versions or downgrade a current store. If the applied version is already newer, it
verifies that actual contract without replaying old steps or relabelling receipts.
Original baseline receipts are retained, including v6–9 baselines; their ordered
v7/10 composition receipts are appended instead of overwriting the baseline. Previously
retained normalized baseline10 histories remain supported. Neither composer is a
request-path API or a grant of legacy execution authority.
