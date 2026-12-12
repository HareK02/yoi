# T-951のレビュー登録502はsource branch名の不一致

新Reviewerの登録502は、通信障害ではなく `source_workdir_ref_mismatch` による前提条件の拒否だった。MRの公開sourceとCoderのcheckoutは同じcommit `37643ea360fce4a55b03ab85fc5f890057ad38b6` だが、branch名が異なる。Serverはcommitだけでなくbranch名の一致も要求する。新しい子sessionのBackend登録は保存されていたが、この子へのレビュー依頼・権限は作られていない。前回の結果不明扱いの子についても、同じ候補へのgrantは存在しなかった。

## 要求とServerの拒否

- MR: `01a25d84-19c2-74c0-a07d-35d013e47628`（T-951）。Coder: `arcadia/01a25d55-5bdc-7332-adea-8ff7065c199b`。
- 新しい子: `t951-current376-new-intent-20261211`、登録ID `01a26319-e4a7-7860-bc24-c31175ee58e8`、session `01a26319-f04b-7eb3-b576-be5f192b2f3c`。
- Coderの `yoi.local/runtime/workers/<Coder ID>/session/segments/01a26266-fa94-74a3-a38f-3be0fa82d686.jsonl` の368行に2026-12-11 03:16:11.034 UTCのSubWorkerSpawn、371行に03:16:14.984のHTTP 502結果がある。call IDは `call_4211be922c0a41a0b126b62d7e08e4e4`。
- tmux Server pane `%0` の03:16:14.958295に、同MRの `POST .../review-capabilities` が `status=502`、`kind=source_workdir_ref_mismatch`、説明 `Current Coder Workdir selector and HEAD do not match the provider-published source ref` と記録されている。単なるgateway timeoutやモデル呼出しの失敗ではない。
- 同じAPIには2026-12-10 22:25:14.679421 UTCにも同じ502がある。前回の候補376への登録も同じ前提条件で拒否されていた。

## 不一致の内容

MRの送信前後の保存ShowMergeRequest（351・380行）とCoderのGit preflight結果（352・381行）は、公開sourceを `work/t951-job-result-ownership`、commitを `37643ea…` と示す。候補への新判定はなく、従来の保存判定は別commit `854d21c…` へのrequest_changesだった。

調査時に接続中Workdir `001a25d54dead00000e` のcheckoutを読取り専用のGit操作で照合した。

- HEAD: `37643ea360fce4a55b03ab85fc5f890057ad38b6`
- symbolic HEAD: `refs/heads/work/t951-adopted-37643ea`
- cleanliness: clean
- HEAD reflogの最終checkout: 2026-12-11 07:22:43 +09:00（12-10 22:22:43 UTC）、`work/t951-job-result-ownership` から `work/t951-adopted-37643ea` へ移動。

従って、今回のsource不一致はcommitの差ではなくselectorの差として説明できる。現在のローカル `work/t951-job-result-ownership` は `be89eeab9772e49aca354dfb9ea669fca95a54cf` を指すため、単純にそのbranchへcheckoutすると候補commitまで変わってしまう。無断のcheckout・reset・branch更新は行っていない。

## 登録結果の照合

`yoi.local/server/server.db` をreadOnlyで限定照会した。token列やPrompt・依頼本文は読んでいない。

- `merge_request_reviewer_child_sessions` には新しい子sessionの行がある。registered_atは2026-12-11 03:16:14.148602005 UTC、status=active。これは子identityの登録であり、モデルの実行やレビュー権限の発行を意味しない。
- `merge_request_review_grants` には新しい子のgrantがない。
- 前回の結果不明扱いの子 `t951-adopted376-readonly-review`（session `01a2620f-8476-7ef1-913b-9e7c540e4283`）にもgrantがない。
- このMRの候補 `37643ea…` に対するgrant自体が0件。最新の正式review_requestedは2026-12-10の別候補への依頼で、その後の正式reviewも同じ旧候補へのものだった。
- 最新thread eventはコメント47、event `01a2631b-3159-7721-b4ec-75b44065b8a3`、2026-12-11 03:17:36.082598006 UTC。新しいreview_requestedやreviewは保存されていない。
- 新しい子の保存segment `01a26319-f04b-7eb3-b576-be60293fc614.jsonl` は3行で、input/invokeなし。停止sourceは2026-12-11 03:16:14.960、reason=stop_requested。親registryのregisteredもfalseのまま。

子session登録とMRのレビュー権限発行は別段階である。今回を「すべて未登録」とは呼ばないが、「レビュー依頼の登録成否は今も不明」とする必要もない。確認した保存状態では、この新旧2件から候補376への遅延判定を提出できるgrantは発行されていない。別候補に属する古いgrantの存続や一般的な同一候補の判定競合は別問題であり、本調査はその設計全体を検証したものではない。

## エラーが不明に見えた経路

調査checkoutは `6d5912b5e42cb624a0e277f10c627b8312aacb1d`。稼働binaryとの完全なsource同一性を別途証明したものではないが、Serverの具体的な拒否ログと実checkout、保存DBを突き合わせている。

- [`scoped_register_merge_request_review_capability`](../../crates/workspace-server/src/server.rs) の22191–22247行は、公開sourceを観測し、Coderのcheckoutを検査してから `store.request_review` を呼ぶ。拒否箇所はレビュー依頼・grantの保存より前である。
- 同ファイル21046–21089行の検査は、repositoryとcleanlinessに続き、正規化branch selectorとHEADの双方を要求する。selector不一致またはHEAD不一致を同じ `source_workdir_ref_mismatch` にする。[接続中Workdirの解決](../../crates/workspace-server/src/server/mr_source.rs) はServerの現在linkとRuntime/providerの観測を使う。
- [`SubWorkerSpawn`](../../crates/worker/src/spawn/tool.rs) の1312–1373行は、子session登録後にreview-capabilitiesを呼び、失敗すると子を停止する。1423–1439行は200/204以外を一律 `Reviewer launch outcome is unknown` にし、Serverの具体的な原因をモデルへ返さない。既知の登録前拒否も通信・保存結果不明と区別されず、Coderには単なる502と再送禁止しか見えなかった。

## 対応と実施範囲

復旧の起点は、旧Reviewerを動かすことではなく、意図した候補376を維持したまま、Coder checkoutとMR source selectorの整合を回復することである。現在のローカルsource branchは別commitなので、候補を変える単純なbranch切替を復旧として自動実行しない。branch一致を必須にする設計自体の妥当性を変えるなら、それは別の設計判断になる。

製品側では、source不一致を一律の502・結果不明として潰さず、登録前の既知拒否、登録済み、保存結果不明を区別できるtyped診断が必要である。内部応答やcapability tokenをそのまま転載するのではなく、安全な原因・受付段階だけを返す。

実施は限定した保存記録、tmux、Git HEAD/branch/status/reflog、Server DBのreadOnly照会、ソースの照合とこの報告の追加。新規登録、Reviewer制御、レビュー提出、checkout・ref更新、認証変更、稼働設定変更、MR/Ticket操作、build/test、commit/pushは行っていない。
