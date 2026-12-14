# Notification routing and evidence

通知は保存済みの事実から作り、案件状態、MR承認、Job実行、Worker起動や操作権限の根拠にはしない。共通の復旧対象では、保存直後の呼出しに加えて起動時・定期走査で同じ保存記録を読む。Ticketのメンション通知はこの再送経路に載せない。

## Ticketの会話

[依頼・返信の例](development/work-items.md)の通知先は、新しい投稿の明示的な`mentions`だけで決まる。本文の`@名前`、`reply_to`、他の会話参加者は宛先を増やさない。`server/ticket_conversation.rs`は投稿者と宛先の権限を検査し、`ticket_conversation_delivery::capture`は投稿と同じトランザクションで通知元を保存する。投稿のreceiptは通知受付の証拠ではない。

- Userには本人用の通知を保存する。これは既読やRuntimeでの受付を示さない。
- Subjectには初回commit後だけ`dispatch_post`で現在の本体への送信を試みる。Workerは起動しない。送信要求は一度だけ確定し、ACK欠落、応答不明、本体交代、投稿の編集や同一入力の再送から新たな送信を許可しない。受付が確認できてもモデルが処理したか、依頼に着手・完了したかは別に確認する。

## Connection inventory

| Committed origin | Capture / decision owner | Recipient and negative outcomes | Delivery / recovery / evidence |
| --- | --- | --- | --- |
| Ticketの会話 | 投稿時に上記の専用経路で保存 | 明示したUser・Subject | 個人通知とSubjectの受付証拠を区別する。 |
| MR review・担当変更・コメント・merge・source観測・公開操作の保存結果 | MR transaction／source観測／publication保存trigger → 共通routing | 保存時点のMR担当Workerを記録し、Ticketの会話参加者から推測しない。コメントはattentionであり、承認・完了・結果へ分類し直さない。 | 保存した宛先・MR担当の操作IDと配送時の権限を再確認する。受信者は現在のMR・担当・公開結果を再読する。 |
| 実装結果・引継ぎ・阻害要因 | 認証されたWorkspace Workerの`TicketImplementationResult` | 通常コメントから推定しない。MRは必須でない。 | 結果と通知元を一緒に保存する。会話参加者を暗黙の宛先にせず、宛先なし（`no_recipient`）でも報告は成立する。 |
| Backend Job accepted result | Result transaction → `notification_routing::jobs` | Fixed recipient, not selected anew during recovery. No target, checker no-findings and stale content suppress without ACK. Domain validation/rendering remains in the adapter. | Common request/ACK/failure ledger, fixed bytes/recipient, startup and periodic recovery; `job_notification_tests.rs` and `server_job_notification_tests.rs`. |
| Explicit WorkerNotify/WorkerSendInput | Authenticated caller | Explicit communication, not automatic business routing. | Existing Worker control boundary; not inferred from Ticket activity. |
| Internal SubWorker → parent / Web subscriptions | Parent-owned execution / UI synchronization | Separate ownership and authorization. | Not migrated into business-notification routing. |

For common routing, the capture adapters and the central event-kind mapping must be updated together.
The tests intentionally exercise unknown kinds and missing source capture: neither
is represented as successful delivery or intentional suppression. Adding a producer
requires a positive persisted-receipt test and a negative/suppression test, not merely
an assertion that a send function ran. `notification_registration_tests.rs`では公開MRイベントと中央mappingの対応を確認する。
コメントも通知対象だが、本文から結果や承認を推定しない。

MR通知のcapture変更は将来の保存に適用し、既存source・request・ACK・宛先証拠を
書き換えない。過去にcaptureしなかったコメントを現在の担当へ遡及配送すると当時の
宛先を推測することになるため、移行時のbackfillは行わない。公開操作の`unconfirmed`
は進行中と結果不明を区別する証拠ではなく、配送受理も公開成功の証拠ではない。

MR source changes are captured when an existing Backend MR operation observes the
provider ref, not by an external Git-push listener. The initial source observation
is saved atomically with MR creation. `mr_open_retains_source_before_first_review_and_observed_result`
uses real Git publication and signed HTTP to cover the opening baseline, a later
source change before review, and result reporting against observation-only evidence.

Legacy Job ACKs and suppressions remain distinct; comments never synthesize a result.
For implementation results the model supplies only Ticket, kind, body and optional MR evidence. Host-side tools
use the durable Tool call identity as the transport replay key. Retrying the same
invocation cannot duplicate a report; a new invocation is a new report, so an unknown
outcome must not be retried blindly with a fresh call. Stored notifications retain
their captured recipient rather than being reassigned during delivery recovery.
For routes with recovery, preparation failures remain retryable and visible; durable fair
scheduling prevents repeated failures from starving healthy or already-pinned work.

## Public diagnostic read

- HTTP: `GET /api/w/{workspace_id}/notification-diagnostics`
- Normal Tool: `NotificationDiagnostics`
- WIP: `notification_diagnostics` on the Ticket collection
- Shared DTOs: `crates/server-api/src/notification.rs`

Filters include Ticket, MR, Job, source event, delivery and exact source
identity. Pages contain at most 100 items. Continue with `next_cursor` and unchanged
filters. Cursors are validated against the Workspace and filters; they are not global
authority. A read uses a consistent database transaction and does not route, retry,
start/restore Workers or modify evidence.

`source_checks` reconciles requested origin references independently of pagination
and recipient filters. A present origin with no captured source is **unconnected**,
not suppressed. An MR-wide check reports whether *any* source was captured; it is not
proof of complete capture. Use the exact `mr-event:<mr-id>:<event-id>` reference to
check a particular event, including a later event after earlier successful capture.
Unsupported origin-reference forms report unknown presence, not absence.

The projection distinguishes awaiting routing, suppression, deferral, historical
recipients, pending/reserved/persisted requests, rejection, failures, uncertain
acceptance and durable Runtime acceptance. Decision/reason remain separate from
current delivery evidence and the last failure. Historical rows are not pending
work. `retry_candidate` is saved evidence, not authorization to send.

`acceptance_outcome_unknown` is conservative: a prepared request without a durable
ACK is sufficient, and does not prove a network attempt occurred. Later preflight
failure cannot disprove earlier acceptance. An ACK identifies the accepted target. Job diagnostics use only the current
notification ledger. The schema migration discards obsolete Job receipts; ordinary
routing and diagnostics do not interpret them or fabricate modern ACKs.

The response contains public references and bounded reason codes, not notification
body text, binding credentials, capabilities, or private session content. Runtime
acceptance is not model comprehension, successful handling, or permission to act;
`model_processing_confirmed` remains false without such evidence.

## Verification boundaries

Store fixtures use actual SQLite transactions, migrations, reopen, concurrent scans
and immutable records. HTTP tests use the authenticated production router. The
Job integration fixtures use the production Worker controller and
persistent session, substituting fixed model output and the deliberate response-loss
boundary. They verify request identity/bytes, one retained session notification,
restart recovery and agreement with public diagnostics. They do not establish real
model decision quality or unbounded exactly-once execution after Runtime receipt
retention expires.

会話通知の検証では `ticket_conversation_delivery::tests` の保存・送信・応答喪失と、`server::tests::ticket_conversation_tests` のHTTP・本人性を分ける。記録用の送信先での確認は実モデル処理の証拠ではない。

Useful focused checks:

```sh
cargo test -p yoi-workspace-server --lib notification_diagnostics
cargo test -p yoi-workspace-server --lib job_notification
cargo test -p yoi-workspace-server --lib implementation_result
cargo test -p yoi-workspace-server --lib mr_notification_
cargo test -p yoi-workspace-server --lib notification_registration
cargo test -p yoi-workspace-server --lib ticket_conversation_delivery::tests
cargo test -p yoi-workspace-server --lib server::tests::ticket_conversation_tests::
cargo test -p worker --lib feature::builtin::ticket::notification_diagnostics
cargo test -p worker-runtime --lib worker_source::tests::
cargo test -p server-api
```

OpenAPI and the affected browser DTO artifacts are generated from the same public
contract. WIP and normal Tool paths share the typed operation and Profile permission
check; there is no separate WIP notification policy.
