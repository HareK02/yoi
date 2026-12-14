# Ticket実応答のWeb適合

`conversation.ts` は一時SQLiteと本番routerから得たHTTP応答をWebの本番parserで読む。通常コメントで明示した宛先と個人通知を照合し、投稿と通知を区別する。旧lifecycle fixture（`roundtrip.ts`）の担当期間やAnswerは過去の契約用であり、現在の依頼・返信手順や成功の証拠ではない。

## 実行選択

rootまたは `web/workspace` で次を実行する。

```sh
deno task test:ticket:real-api
```

root taskはServerの通常lib targetから `ticket_web_roundtrip_tests` を `--ignored` 付きで明示選択する。その後、同じlib artifactの `server::tests::ticket_conversation_tests::` を実行し、成功時だけ公開HTTP生bodyを `conversation.ts` の本番parserへ渡す。会話側のRust stdout（実行結果と生body）は `target/ticket-conversation-real-api/http.log` に残り、stderrはtaskの呼出元へ出力する。Rustが失敗した場合はconsumerへ進まない。User-only/混在メンション、本人feed/cursor分離、membership失効後のfeed/原入力replay拒否、no-resendを扱う。Storeのatomic rollback/replay/editは通常の `ticket_conversation_delivery::tests` が所有する。2つのCargo選択は同じlib compile unitを共有し、filterでbuild境界が小さくなるわけではない。

既存lifecycle bridgeはDenoがPATHに必要なため通常Cargo実行ではignoredとなる。会話HTTPケースは通常Rustテストでも実行する。Deno以外の外部tool、npm取得、network権限、実モデル、稼働Serverは不要。自動jobからもこのtaskを選択する。リポジトリにはCI workflow定義がなく、CIでの実行完了や自動選択は保証しない。

一時DBはRAII、子Denoは `kill_on_drop` とstdin書込みを含むwatchdogで隔離・回収する。認証情報やDBパスは子へ渡さず、子のstdout/stderrを失敗診断へ残す。通信transport自体はRust router内であり、Denoは実HTTP bodyの消費者である。browserのfetch・DOMまでつなぐ製品E2Eとは称さない。

候補の選択や本文編集は `MentionComposer.browser.spec.ts` の局所試験と区別する。HTTP応答の適合だけでは、実際の通知配送、モデルの処理、依頼の完了は確認できない。
