# Shared SQLite source rehearsal

This is an offline rehearsal, not a migration command or a startup mode. Use the example only in a private isolated directory with synthetic data. It neither starts Server nor makes a decision about PostgreSQL admission, Runtime trust, or production downtime. Build it with `test-support` separately from product binaries.

## Establish the source boundary before copying

The source is the one Host catalog selected by `ServerConfig::database_path`, with its original SQLite sidecars in place. The format of record is composed by `store::prepare_connection` and the current Server baseline, not by executing `latest_schema.sql` on its own. Ticket and Merge Request have their own receipts in that same catalog. The example admits only the current composed format (including recognized carried receipts), not every retained version that SQLite startup can upgrade. `yoi-server migrate --legacy-sqlite --dry-run` tests upgrade to the current **SQLite** schema on an in-memory copy; it does not establish a PostgreSQL mapping, prove the source was quiescent, or complete owner recovery. If a different version is present, stop and scope an explicit SQLite upgrade rehearsal on a copy; do not relabel receipts.

Fence both ingress and background execution, drain admitted work, and keep the old endpoint fenced. Stopping user mutation calls alone is insufficient. Enumerate the actual deployment's owners of the file, including:

- Every Server instance and direct/shared-store authority entry point (`WorkspaceApi`, `WorkspaceAuthority`, Ticket/MR stores, hooks and providers). Runtime/Worker callbacks and Host Runtime request authorization can persist writes even for apparently read-only work (`worker_source::runtime_request` consumes a JTI). Disable delivery/retry from Runtime hosts, callbacks, tools, API clients, and local/embedded callers. File owners must stop, not just disconnect from the public listener.
- Startup, direct maintenance/CLI (`serve`, SQLite `migrate`, `hosting-admin`, `bootstrap-auth` and any command that opens the owning store, including the skills reader), and any direct SQLite access. Opening the writable catalog can run migrations, record storage admission, or resume cross-store recovery.
- Notification recovery/delivery, Jobs/Journal, Thread/Ticket/MR and general service hooks, account/authentication, plugin/config adoption and cleanup, and Workspace/Subject/Runtime/Worker/Workdir lifetime operations. In particular, review `WorkspaceApi::new_with_startup_recovery` as well as the continuously scheduled work; stopping periodic timers alone does not drain in-flight work or prevent startup recovery.
- Drive grants/authority and attached SQLite transactions, not just writes to the Drive tree. Drive can hold a write fence on the attached catalog. Drain pending operations and stop these owners too.

Verify that no old or new instance is accepting work, that detached jobs cannot commit later, and that each admitted operation and external side effect is settled or retained in an understood, fenced recovery state. Do not replay uncertain requests to find out. If any writer, cross-owner operation, receipt, outcome, or file association is unknown, stop. The tool pins one committed read snapshot; it cannot detect an externally omitted WAL, prove that snapshot was the last commit if writers remain, or authorize opening the old or new service.

The archive includes every catalog table and its saved values: accounts and access credentials/references, permission state and history, Workspace, Ticket/MR, notifications, Worker/Workdir and repository metadata, Drive **authority**, Jobs, plugins/configuration and protected operations, receipts, allocations, and remaining replay records. Preserve and restrict access as for the original. Separately managed databases and file bodies are not imported as shared catalog rows: Drive tree DB/blob storage, Feature storage owner/lifecycle and domain DBs, Runtime Sessions/Worker and Workdir storage, and any referenced secrets, artifact/config payloads or repositories under their own owners. A reference in the catalog is still part of the source. Quiesce and preserve matching versions of these assets under their own contracts; validate reachability and identities before use. Preserve the catalog's own SQLite storage identity/metadata in its SQLite archive; it is not a new PostgreSQL identity. The file alone does not prove it can be placed under a different Feature storage owner or at a different production path.

## Isolated backup and restore

Use read-only source file access under an authorized private parent; the parent/sidecars must allow SQLite to read/rebuild WAL shared-memory state. Never rename away or discard the source sidecars, open it as immutable, manually checkpoint to make the example work, or use a raw main-file copy as a backup. On Linux, run the compiled example (`cargo build -p yoi-workspace-server --example sqlite_source_rehearsal --features test-support --offline --locked`) with explicit paths in the isolated directory:

```sh
sqlite_source_rehearsal copy "$source" "$archive"
sqlite_source_rehearsal copy "$archive" "$restored"
sqlite_source_rehearsal compare "$archive" "$restored"
```

Provide distinct fresh output names in a private directory with no other actor creating or opening those files. The online backup API reads from one read transaction, including its committed WAL. The copy is closed, reopened and checked before publishing, without overwriting an earlier output. Read-only SQLite can still manage transient locking/SHM state; the example does not write logical records to the source. The result is a standalone rollback-journal image, not a checkpoint of the source. Integrity, foreign keys, schema/receipts, repository and other resource references checked by SQLite startup, allocation state, exact object definitions and ordered typed rows are checked. SQLite-only comparison includes rowids/primary-key order, history and `sqlite_sequence`; it is not a cross-engine hash. If an image fails, preserve the original unmodified with its sidecars, stop before import, and investigate in isolation. After uncertain file publication, reconcile the staged/output state before reuse; never overwrite the source. Record an authorized local checksum of the verified archive (before storing it), and verify it before recovery if the original is no longer available. Record initial/final timestamps, time to fence/drain, copy and verify, archive size, and unresolved operations in the rehearsal evidence; do not infer a production downtime budget.

## Handoff to the formal PostgreSQL mapping

Use the same verified readonly SQLite snapshot as the mapping input and reconciliation baseline. For **each** known source domain, explicitly account for mapped, transformed or SQLite-only records. Preserve stable IDs, reference scope and meaning, history order, permission/grant and revocation state, request/operation receipts, outstanding reservations/recovery records, and remaining replay records. Compare row counts and mapped content by logical keys with typed value equality (including nullability, timestamp precision, exact fingerprint/receipt encodings, and byte payloads); then verify relationships, representative authorization denial, and already-processed/uncertain-operation behavior. Compare the stored next resource counter **per Workspace/kind** and AUTOINCREMENT high-water state with the target's actual next allocations, including deleted high IDs; rebuilding from current `MAX(id)` is not sufficient. Changes in mapped semantics, missing/unknown tables or records, or differences not intentionally accounted for stop the handoff. Rehearse validation, failure and restart against the *formal* PG schema and product path from T-1093 before any cutover. This example does not create a placeholder schema or supply a PG importer.

### Candidate offline dispositions are not import mappings

The offline import inventory explicitly rejects populated tables whose
archive-only disposition is not implemented, even if their names appear in a
mapping list. For the SQLite Worker projection diagnostic allocator, a nonzero
`sqlite_sequence` still blocks import after every diagnostic row is gone.
An empty table or an unallocated marker is not evidence of a retained stream.
Keep the original verified backup; do not clear rows or reset a watermark to
make admission succeed. A successful backup/restore comparison alone is not
permission to omit source state from PostgreSQL.

A separate, agreed archive-only mapping must reconcile a durable disposition
against the same verified source read view before cutover. It can use the one
complete backup already retained; no second replacement archive is needed.
Historical observations, retired verification, and old scan cursors do not
establish current authorization or restart a delivery. Live readers, replay
protection and authority transitions must be validated independently.

### Existing PostgreSQL catalog upgrade boundary

Do not relabel an existing PostgreSQL catalog. Check the supported generations
in the [catalog owner](../../src/worker_source/runtime_request/postgres_catalog.rs).
The product applies supported upgrades in order and advances the version only
when the whole transaction commits. For an older catalog, stop and rehearse
the required intermediate releases on an isolated verified copy with all
admissions and execution fenced. Preserve the original backup and compare
identity, rows, references and allocators before admitting any work.

The SQLite importer preserves Service consumer and recovery evidence, including
outbox allocation high-water positions. Imported evidence is not proof of a
native PostgreSQL delivery attempt. Do not infer that an unresolved delivery
never ran, or allow an old lease to dispatch it on that basis.

Device approvals that already minted an undelivered token must be drained or
expired before an offline rehearsal can admit their saved rows. The new
catalog retains pending approvals and consumed fences without copying cleartext
codes or minting replacement bearers. The existing token ledger is independent.
An expired undelivered approval remains permanently non-exchangeable after
migration, including after a clock rollback.

### Replay and rollback fence

The replay table is keyed by Workspace, Runtime and JTI, not by binding ID, proof family or key fingerprint. Carry the surviving rows, including their expiry and consumption time, without change. The following boundaries are part of the current contract, not migration policy:

- The stock Runtime Workspace client and Worker mutation source issue short-lived proofs (`worker-runtime/src/workspace_request.rs` and `worker-runtime/src/worker_source.rs`). The respective verifiers (`worker-runtime/src/auth.rs` and `workspace-server/src/worker_source.rs`) do **not** enforce a maximum signed lifetime. Runtime request verification requires `iat <= now <= exp`; Worker mutation verification rejects at `now >= exp` and permits a bounded future `iat`, also in the embedded path. Both consume in the same catalog, whose expiry cleanup deletes only `expires_at < now`. Do not confuse the default TTL or an `iat` rule with a hard bound on accepted `exp`. Expiry cleanup under a faster clock can already have removed a row that a slower or rolled-back verifier might otherwise need.
- For remote proofs, verification uses the current active binding's public key in the relevant Workspace and checks the proof's audience and other scope. A revoked or absent binding denies trust **while it stays that way**. Binding identity guards protect current state but are not part of the signed proof. SQLite revoke, replacement and reactivation do not themselves clear these replay rows; physical removal deletes both scoped JTIs and binding audit rows (`store.rs`). A new binding ID on same-key reactivation/re-registration does not by itself invalidate an old signature. A different key excludes signatures from the replaced key only at verifiers that no longer trust the old key; inspect all relevant routes. Treat embedded claims separately: drain their owning processes and in-flight work rather than inferring that rotating a remote binding invalidates them.

Use existing evidence for what it actually covers. The archive shows the surviving replay rows, current binding state and fingerprints, and retained audit/removal receipts; those receipts can identify a removal, not recover erased JTIs or give a maximum expiry. A JTI row does not identify the signing key, and sampled or hashed diagnostics are not a complete issuance/consumption record. Neither a clean copy, binding timestamps, a new binding ID, nor the maximum expiry in the remaining rows can establish the absence or lifetime bound of missing proofs. Include consumption during a failed, apparently read-only, or outcome-unknown business action; a business receipt is not a replay receipt.

Before resuming **either** endpoint, account for every potentially consumed-but-missing proof through the final old admission, including a removal, expiry cleanup, or another incomplete history. A surviving row counts as protection only if it is guaranteed to remain effective until the proof cannot validate anywhere: no pruning ahead of the slowest verifier, backward clock steps that make a pruned proof valid again, deletion or replacement of the row, or removal/re-registration that restores trust without its replay record. Include other cleanup writers and requests already verified but not yet consumed; block or drain them before releasing any needed protection. Do not assume the target cleanup clock matches its verification clocks; both SQLite and the existing PG proof store prune with an `expires_at < now` comparison. If continued protection cannot be established, treat the surviving row as potentially missing as well. Copy success alone does not grant this protection.

Keep both endpoints fenced until every unprotected proof is covered by an independently evidenced condition:

1. **Proven expiry.** Establish a complete conservative expiry bound from trusted issuer inventory, enforced issuance constraints and a proven cutoff, or other evidence that covers all affected proofs. In a stock-only rehearsal, use the latest possible issuer time at cutoff (including issuance clock error and any later issuance of proofs that could still reach the old verifier), plus its proven TTL; do not infer that bound from the stock code or the last HTTP response alone. Require the lowest possible verifier clock, allowing for skew, rollback and whole-second rounding, to remain **strictly later** than the bound for Runtime request proofs or a mixed/unknown family. Equality suffices only for a proof known to use the Worker mutation expiry rule. Use the slowest applicable verifier, not the archive host's current clock. Include this wait after fencing in the outage estimate; if no finite bound is established, no finite reopening time is established.
2. **Proven loss of trust.** Prove old credentials/claims cannot validate on **any** path to resume, and that startup, re-registration or restoration cannot reintroduce their trust. For remote keys, distinguish actual key replacement or maintained revocation from a registration-ID change or same-key reactivation. This option can interrupt Runtime/Worker traffic, require authorized owner operations and coordinated key distribution/re-registration, or affect every client if the scope cannot be limited. A changed endpoint or audience is not a generic remedy and may require reconfiguring all callers; it does not protect a fallback that accepts the old audience. Do not perform or prescribe blanket setting or permission changes here. No scope may reopen on missing evidence; do not invent JTIs, a default wait, or new authorization behavior.

Synthetic contrasts (seconds are illustrative, not a recommendation): with a proven maximum expiry of 200, a verifier floor of 200 leaves Runtime request proofs potentially valid; a maintained floor of 201 excludes them by time. A displayed 201 with an allowed one-second rollback is still a floor of 200 and must hold. Suppose all proofs missing at backup are already expired, but a copied JTI still has expiry 200. A cleanup writer sampling 201 can delete that row while a verifier at 200 would still accept the timestamp. The copy does not justify reopening unless that loss is prevented, all applicable verifiers have passed expiry, or old trust is proven excluded. The same applies if physical removal followed by same-key registration can erase a retained JTI before expiry. An unknown issuer or expiry bound must hold even long after the default TTL. For trust, compare a revoked binding with one reactivated under the same key, and a verified old-key exclusion with a restoration that reintroduces that key. The SQLite fixture uses only public-key-shaped bytes and simulated consumption: it distinguishes records retained at expiry equality from records removed on physical deletion and shows that restore can preserve a same-key binding without recovering the missing JTI. It is not a signature verification or end-to-end admission trial. Measure the combined restart and rollback conditions later against the formal Server path.

**Rollback is a separate evidence check.** Prove the new endpoint has not accepted any writes, including replay consumption and startup/background or cross-owner activity, before discarding it and considering the old endpoint. Reapply the same clock/trust decision to the *actual restored* state and its next startup, not to a PG state whose restrictions have been discarded. Once the target received writes, or the outcome is unknown, keep both fenced and reconcile its actual data, replay state and external effects under their respective owners. Do not restart a stale SQLite image or resend a request to resolve uncertainty. Even with a clean archive, unknown issuance, clock, trust or target write evidence means the corresponding operational resumption is not permitted.

## Cutover decision record

See the [T-1090 shared catalog cutover checklist](POSTGRES_CUTOVER.md) for the PostgreSQL selector, end-to-end evidence gates, and rollback/forward-recovery decisions. This source-only rehearsal does not satisfy those gates by itself.
