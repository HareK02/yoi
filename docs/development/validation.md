# 変更の検証

変更した契約を確認できる検証を選び、実行した範囲と未確認の範囲を区別する。広いcheckの成功で、変更した境界のテストを代替しない。

## 常用・変更影響・フルの選択

開発中もMR最終候補も、常用の小集合に変更影響の検証を追加する。常用成功は変更の正しさ全体を保証しない。フルは、狭い検証では影響を説明できない横断変更、広域確認が必要な場合、明示要求等から選ぶ。フル未実行・全成功未確認だけで完了・レビュー・mergeを一律に拒否せず、関連回帰の失敗・要求未充足・影響不明を解決する。compile・型・生成整合性・format等の検証はテスト区分とは別であり、一括免除しない。

- **常用**: rootの`deno task test`（`test:daily`、`test --suite daily`も同じ）。対象の正本は[`tools/test.ts`](../../tools/test.ts)の`DAILY_RUST_PACKAGES`・`supportTestCommands`。Rust公開契約の履歴codec/復元とerror wire契約、WebのHTTP/失敗受信、命名検査toolを選び、通常全体を暗黙には起動しない。Rustは選択したintegration targetの全caseを毎回compile・列挙・実行する。共有JSON/バイトfixtureの読取りを含むが、Server/Runtimeの実DB・起動・認可や全Web描画、全crate・全feature・Wasmの検証ではない。
- **変更影響**: 下記のCargo target/filterとWebのfile/filter等、所有者の既存入口で追加する。変更ファイル名からの自動推定や「dailyだけで十分」という判定はしない。選択理由と未確認範囲を記録する。runner変更では`deno task test:runner`を追加し、選択対象の欠落・重複と失敗・timeout・取消・ignoredの伝達を検証する。
- **フル（通常全体）**: rootの`deno task test:full`（`test --suite full`）。通常のCargo workspace（`yoi-e2e`を除く、選択構成のdefault features）のtest targetとdoctest、Web unit/component、Web-UX unit、runner/命名toolのテスト。全feature・全platform・全ignored・存在するすべての試験という意味ではない。対象の正本は同runnerのfull分岐と呼び出す各taskに置く。
- **特殊opt-in**: E2E、実browser、実provider/API、systemd等は通常全体とは別に、下記E2E入口、Web所有の`test:browser:*`、rootの`test:ticket:real-api`・`test:workdir:systemd`や所有targetの前提に従って明示選択する。通常全体の成功で代替せず、必要な環境・費用・権限を確認する。

常用集合を変えるときは検出したい故障と、追加で守れない境界を先に示す。選択の正本をrunnerに保ち、compile・生成・fixture・内部build・待機を含むcold/warmの代表条件で再計測する。配置・test名・unit/integrationの呼称、または少数caseだから安いという推測で選ばない。case filterはtest binaryのcompileを除かず、Web全体のtaskはschema生成、Pluginのtargetは内部guest build、Serverのcaseは共有DB fixtureを伴い得る。選択を狭めた分は全体の高速化と呼ばない。

たとえばWebの局所的な受信処理なら、常用に加えて変更したmoduleのfile/filterと利用側の契約試験を選ぶ。共有error型・feature・lockfile・生成元・DB初期化の変更なら、Rustの所有target、利用側の結合target、影響するfeature構成・生成整合性を追加する。狭い構成の成功をworkspaceのfeature統合やDB/実HTTP接続の証拠へ広げない。必要な境界が絞れなければ通常全体や該当opt-inを選ぶ。

選択方法の根拠は[Cargoのpackage/target/feature選択](https://doc.rust-lang.org/cargo/commands/cargo-test.html)を参照する。`--lib`はintegration targetを含まず、`--doc`は別の選択で、case filterはcompile後のlibtestへ渡る。[nextestのfiltersets](https://nexte.st/docs/filtersets/)も依存・逆依存や集合の選択を扱うが、本リポジトリでは既存Cargo/Web選択とrunnerの隔離・診断を再利用し、常用集合のためだけに別runnerや新依存を導入しない。

## 文書とrustdoc

文書だけの変更では`git diff --check HEAD`に加え、移動・削除したファイルへのリンク、ソースのinclude、テストや生成処理の参照を確認する。crate READMEやrustdocを変えた場合は、対象crateのドキュメント生成とdoctestも確認する。通常無効のfeatureでだけ存在するitemへのリンクは、その構成でも検証する。

通常・明示検証の入口と責務の切り分けは[テスト地図と固定IDチェックリスト](test-map.md)を参照する。

## Rustコード

[テスト設計規則](rust-testing-strategy.md)に従い、開発中は変更を証明する最小のtarget・filterを使う。

```sh
cargo test -p <crate> --lib <test-or-module-filter>
cargo test -p <crate> --test <test-target> <test-filter>
```

完了前にはworkspace rootで必ず`cargo check`を実行し、TUI・Serverを含む通常のcompile closureと変更crate全体を確認する。公開型の変更ごとにreverse dependencyを推測して`-p`を列挙する運用にはしない。

```sh
cargo check
cargo test -p <changed-crate>
cargo fmt --all -- --check
git diff --check HEAD
```

単体・コンポーネント・結合はいずれも通常のテストであり、SQLite、loopback、隔離子プロセスが必要なだけで特殊opt-inへ移さない。常用集合に入っていなくても、影響するtarget、製品feature、test-only target、別crateが所有する結合suiteを追加する。`cargo check`はテストを実行せず、`--lib`だけでは外部integration-test targetを実行しない。

Workspace全体、`--all-targets`、Nix/Dockerなどの重い検証は、変更した境界を狭い検証では確認できない場合か、明示的に求められた場合に選ぶ。既存の無関係なformat差分を混ぜない。公開APIや生成元を変えた場合は、所有する生成処理と差分検査で生成物との一致を確認する。

Linuxの常用と通常全体は同じrunnerを使う。`--jobs N`は同時実行するtop-level suite数の上限で、内部のCargoやWeb runnerの並列性とは別である。通常全体では大きいRust targetの列挙した全ケースを重複なくprocessへ分配し、同一process内の共有資源への競合を減らす。個別調査には引き続きCargoのtarget/filterを使う。

外側build・Rust列挙・本体実行と総待ち時間を分けて計時する。通常全体のdoctestは隔離した一つのCargo commandを一度だけ実行し、依存・ライブラリbuildの成功した`build-finished`から本体のsuite予算を開始する。rustdocによる個々の例のcompileと実行は本体予算に含む。Cargo compile準備中は他のsuiteを起動せず、compile失敗・境界未到達を本体成功へ読み替えない。準備の移動を速度改善と呼ばず、総待ち時間も比較する。選択した範囲内の失敗・timeout・列挙失敗はrunnerの失敗とし、取消は非0で伝達する。各processの途中ログ、選択したケース、結果、区分つきsummaryは`target/normal-tests/`に保存する。listed名にはignoredも含まれ、選択件数を実行成功件数と呼ばず、各suiteのログでpass/fail/ignoredを確認する。対象外は未実行であり、skipや成功へ付け替えない。timeout・取消時の回収はLinuxの同じprocess group内を対象とし、自ら別sessionへ離脱した子孫までは保証しない。

## 状態契約の命名検査

完了前に次を実行する。例外一覧を機械的に増やして合格させず、必要な保存互換・検証・禁止規則の記述だけを理由付きで扱う。

```sh
env -u LD_LIBRARY_PATH deno run --allow-read --allow-run=git tools/check-state-contract-names.ts
```

## Webとレビュー

描画結果が変わるWeb UI変更には、type check・testに加えて実装者自身の[目視確認](ui-ux/visual-review.md)を必要とする。画像の生成、HTTP成功、後段Reviewerへの委託だけでは代替できない。

Ticketに対するレビューでは、差分のもっともらしさだけでなく、現行の要求と受入条件を満たすかを確認する。レビュー判断と実行可能な検証は互いの代替にしない。

## E2EとCI

製品を組み立てる利用場面の検証は、`tests/e2e`の共有harnessを使う。必要なbinary・製品feature、隔離・回収、timeout、診断をsuiteに明記する。稼働中の開発環境を借りたり、crateごとに別の製品起動基盤を作ったりしない。

```sh
cargo test -p yoi-e2e --features e2e --test <target> <test-filter>
```

このpackageは`default-members`に含まれず、対象には`e2e` featureが必要である。通常のroot実行やfeatureなしのWorkspace実行をE2E成功として報告しない。選んだ利用場面と実結果、または未実行を記録する。

CIがある場合も、jobが主張する区分・target・製品featureを実際に選択する。E2Eや特殊環境は通常全体と別に選択し、必要になる変更と前提を明記する。この区分のためだけに固定周期、外部CI設定、branch protection、人の承認gateを新設しない。

suiteの追加・変更時は、既存jobからの呼出しがあれば選択条件を整合させる。未配線・外部CI未確認ならその事実を記録する。CI方針の記載やローカルの成功だけから、CIで実行済みと判断しない。
