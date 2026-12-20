# 開発時のテスト地図

変更した契約から主担当を選ぶ。実行・記録の規則は[変更の検証](validation.md)、どの層で何を証明するかは[テスト設計規則](rust-testing-strategy.md)に従う。実数・過去の失敗と時系列は[実験履歴](../report/t922-test-landscape/README.md)に置く。現行の登録・選択・assertの正本はコードであり、過去の一覧を現在の成功や網羅性に読み替えない。

| 領域 | 保守する入口・主担当の保証 | ここだけでは証明しないこと |
|---|---|---|
| RUST | [WorkspaceのCargo選択](../../Cargo.toml)と[通常runner](../../tools/test.ts)。純粋規則は各crateの小さなテスト、保存・認可・実行所有者は当該境界の実接続（例：[Server](../../crates/workspace-server/src/server/tests/)、[Runtime](../../crates/worker-runtime/src/)）。成功側だけでなく、失効・不一致・再試行時の拒否/非更新を主担当で確認する。 | 同じfixtureを使うだけでは同じ契約ではない。単体テストは製品の起動・接続・回収を証明しない。 |
| DOC | 通常runnerのCargo doctest。公開例が実際にcompile・実行できること。crate READMEを変更するときは[生成・通常無効featureの検証規則](validation.md)も適用。 | doc build成功は例の実行成功ではなく、通常構成は任意featureを含まない。 |
| WEB | [Workspace Web tasks](../../web/workspace/deno.json)のunit/component。フロントエンドの入力変換、API応答やunknown/拒否の表示判断、コンポーネント状態。 | モック応答はBackendの署名・認可・永続化を証明しない。 |
| UX | [Web UX検証ツール](../../tools/web-ux/deno.json)のunitと[目視確認規則](ui-ux/visual-review.md)。ツール自身の規則と、変更した代表画面の表示確認を分ける。 | unit成功で表示を承認せず、代表スクリーンショットを全画面テストやUI操作シナリオE2Eにしない。 |
| TOOL | [通常runnerのtool検証](../../deno.json)と対象toolの契約テスト。引数・観測・スコープ・回収のうちそのtoolが所有する境界。 | runner自体の選択や製品全体の動作とは別。 |
| E2E | [製品E2E harness](../../tests/e2e/Cargo.toml)と[明示環境検証](validation.md)。選んだ製品feature・fixtureを明示し、Server/RuntimeをAPI/protocolで接続して操作結果・拒否・取消/回収を確認する。 | 任意入口や外部fixture未供給を通常成功に足さない。UI操作シナリオE2Eは採用しない。 |
| BUILD | [Cargo profile/構成](../../Cargo.toml)と各生成元。compile-failは拒否境界、生成の照合は所有する生成元と出力の一致を確認。外側buildとtrybuild等の内部buildを分ける。 | warmでの実行時間をcold buildと混ぜず、全生成経路が走ったと仮定しない。 |
| RUNNER | [通常runner](../../tools/test.ts)と[runnerテスト](../../tools/test.test.ts)。実artifactからの列挙、分割の欠落・重複なし、隔離、失敗/timeout/取消と報告。`--jobs`はtop-level枠。 | 発見完了はテスト成功ではない。個々の保持・認可の主担当は製品側の検査。 |

## 固定IDチェックリスト

セルは個別のチェック項目。チェックの達成は対象箇所・選択・source・条件を固定した証拠に対する判断であり、この表に可変の成功件数や進捗は転記しない。複数領域にまたがる場合は、保証の主担当と接続で別途確認する境界を分ける。

| 領域 | 静的観察 | 実列挙 | 測定 | 改善判断 | 実装 | 効果/保証検証 | 独立レビュー | 反映 |
|---|---|---|---|---|---|---|---|---|
| Rust | RUST-S | RUST-L | RUST-M | RUST-J | RUST-I | RUST-V | RUST-R | RUST-P |
| doctest | DOC-S | DOC-L | DOC-M | DOC-J | DOC-I | DOC-V | DOC-R | DOC-P |
| Web | WEB-S | WEB-L | WEB-M | WEB-J | WEB-I | WEB-V | WEB-R | WEB-P |
| UX | UX-S | UX-L | UX-M | UX-J | UX-I | UX-V | UX-R | UX-P |
| tool | TOOL-S | TOOL-L | TOOL-M | TOOL-J | TOOL-I | TOOL-V | TOOL-R | TOOL-P |
| E2E | E2E-S | E2E-L | E2E-M | E2E-J | E2E-I | E2E-V | E2E-R | E2E-P |
| build/生成 | BUILD-S | BUILD-L | BUILD-M | BUILD-J | BUILD-I | BUILD-V | BUILD-R | BUILD-P |
| runner | RUNNER-S | RUNNER-L | RUNNER-M | RUNNER-J | RUNNER-I | RUNNER-V | RUNNER-R | RUNNER-P |

- **S**：入口、静的所属、未把握を確認。静的件数を実行件数としない。
- **L**：実binary/runner登録を列挙し、所属・ignored・動的展開・欠落/重複を照合。
- **M**：外側build/内部build・準備・実行・待機・回収とwallを区別し、選択・cache・負荷・並列・計測の差を記録。分離できない区間は未分離とする。
- **J**：Mと必要な正負の保証に基づき、改善・不要・不明を理由付きで判断。
- **I/V/R/P**：選んだ改善の実装／同条件の効果と保持すべき保証の確認／その対象の独立レビュー／承認sourceの反映証拠。それぞれ別判断で、除外診断を改善のIやVに数えない。

既存の下位項目（X）は該当段階を掘るための問い。詳細と当初の返却条件は [RUST-X1–4 / DOC-X1–2](../report/t922-test-landscape/rust.md)、[WEB-X1–3 / UX-X1–3](../report/t922-test-landscape/web.md)、[BUILD-X1–3 / RUNNER-X1–3 / TOOL-X1–2](../report/t922-test-landscape/build-runner.md)、[E2E-X1–4](../report/t922-test-landscape/e2e.md) の履歴を参照する。Xをテスト件数に加えず、旧問いの前提が変わったら現行コードと対象版で再判定する。

## 入口や保証を変更したとき

1. 対象の入口・主担当assert・正負の境界を確認し、選択集合を変えるなら欠落・重複・既存ignoredの差も照合する。通常と任意の入口を混同しない。
2. 責務・保証・入口の変更はソースと同じ変更でこの地図を更新する。IDは再利用/採番し直しをしない。分割や廃止が必要なら旧ID→後継または廃止理由と、影響する段階を残す。実行件数や一時的な調査項目を地図へ写さない。
3. [検証記録](validation.md)に対象ID・版・証拠・未確認を結び、長い計測や比較は実験履歴へ保存する。古い履歴の数字や当時の到達を上書きしない。旧入口と新入口のリンクを検証する。
