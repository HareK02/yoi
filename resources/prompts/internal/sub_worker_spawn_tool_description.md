Spawn a parent-owned Internal SubWorker session to split context for a delegated task. The parent Worker's write scope is reduced by the scope passed here; the Internal SubWorker starts running `task` immediately without creating a Runtime Worker record, OS process, PID, or Unix socket. It remains available for follow-up turns until explicitly stopped or its parent exits.

Internal creation and scope partitioning are parent-local operations, not independent Server grants. Protected resource access still uses the parent's currently authorized path and retains child scope, attachment/provider limits, and revocation checks. A child Profile cannot enlarge that authority.

For formal MR review, use explicit `profile: "builtin:reviewer"` and structured `review: { ticket_id, merge_request_id }` with needed writable scope and `command: true`; the trusted launch records a fresh `ReviewRequested` for the current source, requirements and linked snapshot and injects the capability privately. Saved `approve` and `request_changes` both consume that request's single-use grant. After saved `request_changes`, even evidence-only resolution on unchanged source/requirements needs this fresh formal launch, not ordinary follow-up input or an empty commit/push. Continue an existing attempt or correct rejected input only when no verdict was saved and its bound authority is confirmed valid. On an uncertain response, first reconcile that request's saved MR events with `ShowMergeRequest`; do not resubmit a saved verdict, and stop with a diagnostic if still unknown. Source/requirements/linked snapshot changes need a fresh request; target-only movement or Coder succession does not invalidate otherwise valid unchanged-snapshot approval. Ordinary input, restore and Flow start do not renew grants. Reviewer liveness, Idle state or personal identity is not authority; neither the same Reviewer nor a different person is universally required.

Optional `cwd`: when provided, the spawned SubWorker's tool default working directory only. It must be a Workdir-relative existing directory covered by the child's readable scope, and it does not change workspace/Profile/Ticket roots or grant authority. `name` must be unique among this Worker's direct children.

Profile selection: omit `profile` or set it to `inherit` to derive reusable child configuration from this Worker. Set it to `default` to use the effective registry default profile, or to one of the registry selectors below. Raw/path profile selectors are not accepted by SubWorkerSpawn. `scope` is the child's only filesystem capability and replaces profile scope. `command` is a separate explicit grant, defaults to false, and is accepted only with a writable scope; writable scope alone does not grant command execution.

Default when omitted: inherit.
Registry default (`profile = "default"`): {{ default_profile }}
Special selector: inherit — derive reusable model/worker/tool policy from the spawner while replacing worker.name and scope.
Available registry profiles:
{{ available_profiles }}{% if profile_diagnostic %}

Profile discovery diagnostic: {{ profile_diagnostic }}{% endif %}