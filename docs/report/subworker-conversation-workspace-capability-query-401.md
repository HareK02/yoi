# SubWorker会話の署名対象query不一致による401

Workspace identity認証のSubWorker会話接続には、署名発行後に `internal_session_id` queryを追加する不整合がある。今回のarcadia接続設定はこの認証方式であり、利用者提示の `worker_protocol_connect_failed / HTTP error: 401 Unauthorized` と整合する。ブラウザのログイン拒否や子会話データの不在とは別の、ServerからRuntimeへのWebSocket handshakeの問題である。

## 対象と保存状態

- 親Worker: `arcadia/01a261ae-9da1-7771-a3f8-774bd22509fd`、表示名 `T-960 remove Evidence panel Coder`。
- 対象Workspace: `0197a949-4b6b-7f2a-9d9a-1f87e3a4c5b6`。Server DBのWorker registryはこのWorkspaceとRuntimeを指し、retentionはnormal。
- `yoi.local/runtime/workers/<親ID>/worker.json` の状態はidle/runnable。`external/builtin.sub-worker/registry.json` に子 `t960-review-c962`、登録ID `01a261c2-bc1c-7a23-9b6c-c837580b2eed` があり、registered=true、stop_requested=false、last_error=nullだった。これは保存状態であって、現在の子実行完了の証拠ではない。
- 子の保存先は同ディレクトリの `children/<子登録ID>/`。metadataはactive session `01a261c2-bc58-7602-819c-ac5635a275c8`、segment `01a261c2-bc58-7602-819c-ac67d27e41d4` を指し、約19 MBのsegment実体がある。内容・秘密・プロンプトは報告に転記しない。
- `yoi.local/server/server.db` をreadOnlyで照会した。対象bindingのRuntime endpointは `http://127.0.0.1:38800`、authentication_modeはworkspace_identity、revoked_atはnull。鍵素材やtokenの値は照会・転記していない。
- tmuxのServer pane `%0`、Runtime pane `%5` を確認した。観測時のプロセスはServer PID 3191532、Runtime PID 3298390。保持範囲に今回の401と一意に対応するrequest-ID・認証拒否本文はなかった。Serverにある別のHost authorization 403は今回の401へ帰属させない。

## コード上の拒否経路

調査checkoutは `6d5912b5e42cb624a0e277f10c627b8312aacb1d`。稼働binaryとcheckoutの完全なsource同一性を別途証明したものではない。

1. [`RemoteRuntimeClient::observation_source`](../../crates/workspace-server/src/hosts.rs) の8513–8525行は、queryなしの `/v1/workers/{親Worker}/protocol/ws` に対して、GET・workers:protocol・対象Worker・空bodyを束縛したWorkspace capabilityを発行する。
2. [`connect_workspace_internal_worker_protocol` と `connect_remote_worker_protocol_selected`](../../crates/workspace-server/src/server.rs) の38621–38630、38737–38760行は、同じsourceを取得後、URLに `internal_session_id` を追加する。Authorizationには元のBearerを流用し、最終URLへの再署名はしない。
3. [`require_runtime_auth`](../../crates/worker-runtime/src/http_server.rs) の2295–2342行は、実リクエストのpathとquery全体を検証期待値にする。[Workspace capability verifier](../../crates/worker-runtime/src/workspace_issuer.rs) の750–751行は、この差をWrongPathAndQueryとして拒否する。middlewareの2356–2362行が401へ変換する。子会話の選択処理より前の拒否である。
4. Serverの38761–38784行はhandshake失敗をworker_protocol_connect_failedで包み、HTTP error: 401 Unauthorizedという表示になる。現コードの文字列化ではHTTP拒否本文を引き継がないため、利用者の表示だけから下位enumを実測したとは扱わない。

通常Workerには後付けqueryがないが、SubWorkerの選択では署名対象と実送信先が必ず異なる。query後付け箇所のblameは `c152f880a`。別経路のRuntime一覧購読が正常でも、個別SubWorker会話の署名が正常である根拠にはならない。

## 既存検証の穴と必要な修正

[選択sessionの購読テスト](../../crates/workspace-server/src/server/tests/selected_session_subscription_tests.rs) のremote peerは固定Bearerとqueryだけを確認する（84–110、285–289行）。別のclient接続テストはembedded Runtimeを使う（360行以降）。このため、実Workspace capability検証を経由するremote SubWorker接続の不一致を検出できていない。

修正対象はServer側の接続生成である。子選択queryを含む最終path/queryを確定してから、その接続用に新しいcapabilityを発行する必要がある。Runtime側のquery照合の削除、別Bearerへのfallback、鍵や会話データの再作成で回避しない。回帰確認では実署名発行と実Runtime認証middlewareをつなぎ、通常Worker・子選択・再購読を確認する。

今回確認したのは、保存された実環境の認証方式と、401を必然的に返すソース上の不整合である。元の失敗要求のHTTP拒否本文・token claimsは採取しておらず、稼働binaryの完全同一性やその要求で返った下位enumは未確認。この限界を、認証情報の再発行や操作再送で埋めてはいない。

## 実施範囲

調査はtmuxの読取り、限定した保存metadata・registry・ファイル存在確認、Server DBのreadOnly照会、ソースとgit blameの照合。補助Workerの保存報告を読み、親でも署名・query追加・検証・fixtureの具体コードを確認した。製品コード、稼働設定、認証状態、Ticket状態の変更、接続再送・再起動・build/test・commit/pushは行っていない。変更はこの調査報告のみで、既存の未commit報告は保持する。
