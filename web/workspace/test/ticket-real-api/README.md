# Ticket実応答のWeb適合

rootまたは `web/workspace` で次を実行する。

```sh
deno task test:ticket:real-api
```

Serverの `server::tests::ticket_conversation_tests::` を実行し、成功時だけ公開HTTP生bodyを `conversation.ts` の本番parserへ渡す。会話側のRust stdout（実行結果と生body）は `target/ticket-conversation-real-api/http.log` に残り、stderrはtaskの呼出元へ出力する。Rustが失敗した場合はconsumerへ進まない。User-only/混在メンション、本人feed/cursor分離、membership失効後のfeed/原入力replay拒否、no-resendを扱う。Storeのatomic rollback/replay/editは通常の `ticket_conversation_delivery::tests` が所有する。

`TicketTimelineBackend.browser.spec.ts` は `fixtures/` の保存済み会話から現行Ticket詳細用に不要な項目を除いたデータを使う。変換とハッシュは `activity-responses.provenance.json` に記録する。これはDOMまでの局所検証で、新しいBackendの実行や実session配送の証拠ではない。
