# Workdirコマンドのホスト予算未設定による起動拒否

今回のT-921のブロッカーは、Runtimeの隔離準備時に有限メモリ予算を決定できないことだった。再起動しただけでは不足するホスト設定は補われない。利用者から提示された照合IDの保存結果、同時刻のRuntime警告、実効設定とソースの拒否条件を照合した。設定変更、コマンド再送、Runtime再起動は行っていない。

## 対象と観測

- 利用者指定: W-1209 / Workdir `001a22442f8a4000003`。
- 照合ID: `01a26044-feb3-7ac2-8e12-008f7253b25a`。
- 調査checkout: `59b004b633c5a534c6c551161d3f3a8c78c405f5`。稼働artifactの完全なビルドsource同一性を別途証明したものではない。
- Server DBをread-onlyで照合したところ、Workdirはrepository / `arcadia` / presentで、未解除のmain linkはWorker `01a22443-ac5c-7d92-aa73-c3312cdf4df2`を指していた。
- このWorkerの保存session segment `01a26044-5e60-7082-86e0-04de4ca402a9.jsonl`の54行目に、照合IDが一致するTool結果がある。Runtimeデータrootは `/home/hare/.local/share/yoi/runtime`、segmentはその `workers/<worker_id>/session/segments/` 配下。結果時刻はログ基準 `2026-12-10T14:04:24.750Z`。
- 保存結果は `status=failed`、`process_failure.stage=spawn`、`reason=unsupported`、`exit_code=null`、`output_collection.state=not_started`、stdout/stderrとも0 byte。`resource_outcome`は `setup_unconfirmed`、`oom=unknown`、`cleanup_confirmed=true`。コマンド本体が実行された結果ではない。
- 再起動後のRuntime PIDは3049316、tmux paneは `%5`。その `14:04:24.560805Z` の警告は、共通cgroupに有限メモリ予算がなく `command-host.toml` にホストの `memory_max` が必要という内容だった。警告自体には照合IDがないため、保存Tool結果の時刻・分類および実効条件と突き合わせた。

## 原因を確定する条件

現行の [`CommandHost`](../../crates/workdir/src/command_host.rs) は未設定でもsystemd隔離を必須とし、自動予算は共通cgroup祖先の有限 `memory.max` からのみ算出する。物理RAM量からは推定せず、unconfinedへも自動fallbackしない。この契約は取り込み済みcommit `95dd0be5b` に含まれる。旧 `YOI_WORKDIR_COMMAND_*` 環境変数は現行policyの入力ではない。

稼働Runtimeの環境では `YOI_CONFIG_DIR` と `YOI_HOME` が未設定、`XDG_CONFIG_HOME=/home/hare/.config` だった。[path解決](../../crates/manifest/src/paths.rs)上の設定ファイル `/home/hare/.config/yoi/command-host.toml` は不在だった。Runtimeは[起動境界](../../crates/worker-runtime/src/main.rs)でこのpolicyを一度読む。

共通祖先 `/user.slice/user-1000.slice/user@1000.service`、その親 `user-1000.slice`、`user.slice` はすべて `memory.max=max`、`memory.oom.group=0` だった。`user@1000.service` の実効 `OOMPolicy=continue` は満たしている。今回の拒否はowner OOM policyではなく、明示予算も有限の自動予算源もない条件に一致する。

[`systemd::prepare`](../../crates/workdir/src/local/command_transport/systemd.rs) は `resolve_memory` → `automatic_memory_max` で上記警告を出し、`io::ErrorKind::Unsupported` を返す。[実行処理](../../crates/workdir/src/local/command_transport.rs)はこれを `spawn` の失敗および `SetupUnconfirmed` に変換して返し、後段の `command.spawn()` には到達しない。任意のコマンドを同じ設定で繰り返しても解消しない。

## 必要な復旧と未確認範囲

運用側で、Runtimeと他provider・稼働プロセスの合計余裕を考慮した有限のホスト予算を決める必要がある。今回の最小の対象は、隔離を維持したまま上記ホスト設定へ `memory_max` を指定し、同時実行数を抑えること。個別コマンドやWorkerの公開API引数でホストpolicyを上書きする問題ではない。共有祖先全体への有限上限設定は別の運用判断であり、調査のためには変更していない。

設定はprovider起動時に保持されるため、ファイルを作るだけでは既存Runtimeに反映されない。適用に必要なRuntimeの再起動は利用者が行い、その後、管理された小さい確認コマンドで隔離所属・上限・終了結果を確認してからT-921の実行へ戻す。今回は予算値の決定・設定・再起動・受入確認を行っておらず、後続のsystemd scope作成やwrapper検証まで成功するとは未確認である。保護を無効にする回避は提案しない。

Runtimeが属するtmux scopeは別途 `OOMPolicy=stop` だった。これは今回の有限予算欠如を返した直接条件ではなく、既存の[OOM隔離調査](2026-11-24-workdir-command-oom-isolation.md)で区別している運用上の停止波及対策に属する。今回の調査では変更していない。

調査に使った処理は、tmuxログ、限定した `/proc` 環境・cgroupファイル、systemd property、保存診断およびDBのread-only照会。製品コード・稼働データ・Ticket状態に変更はなく、製品ビルド・テスト・失敗コマンドの再実行も行っていない。報告文書だけを追加し、既存の未コミット調査報告は保持した。

## 最初の設定統合（統合先を訂正、未適用）

上記は `59b004b63` の調査時点の記録である。最初の修正では独立した `command-host.toml` を廃止し、既存の `server.toml`、`yoi-server init-config` と設定読取りを共通化した。しかし、実行ホストが所有するRuntime・共有CLIの設定をServer設定へ統合した点が不適切だった。利用者の指摘を受けてこの統合先は取り消しており、以下の検証結果もその最初の候補に限る。Serverの設定・テンプレートへの変更は現候補には残していない。

ホスト予算の実行上の保持とadmissionは引き続きWorkdirが所有する。Runtimeは待受開始・provider構築より前、External共有はgrant作成より前に共通のcgroup予算とowner policyを検査する。実コマンドのscope作成・wrapper検証は実行時にも継続する。予算不明時の拒否は解除しておらず、共有設定へ運用上の予算を記入する必要は残る。稼働設定への記入・再起動・T-921の再送は実施していない。

検証は `target/validation/shared-host-config/` に記録した。root `cargo check` と、共有設定3件・Workdir host予算3件・cgroup予算2件・Runtime設定2件の重点テストが成功した。Serverの `server_config_cli` は600秒のビルド上限で終了し、3件のテスト本体は未到達。終了後に所有するscopeがinactiveであることを確認した。追加の重いビルドは行わず、CLI共有側テスト、crate全体・標準suite全体、rustdoc/doctestおよび製品E2Eは未実行とする。上限到達はテスト失敗・baselineでの実再現・passのいずれにも扱わない。完全な検証完了を主張しない。

## 実行側の設定への訂正（未適用）

Runtimeは自身の `ProcessConfig` の設定入力として `runtime.toml` を読み、`worker-runtime init-config` でテンプレートを生成する。External共有CLIは既存の `client.toml` 型・読取り経路に `[workdir.command]` を載せる。双方の `--config` はそれぞれ自身のファイルを指定し、別ホストやServerの設定を暗黙に取得しない。共有するのは [host_config](../../crates/manifest/src/host_config.rs) のpolicy型・値検証・bounded readerと、Workdirの実行保護であり、設定ファイルの所有者ではない。

Serverのbrowser設定、Workspace/Profile権限、RuntimeとExternal共有プロセスそれぞれの予算を混同しない。旧 `command-host.toml` の読取りやServer設定へのfallbackは設けない。Runtimeの待受前・共有CLIのgrant前に行う不足診断と、実行時の再検証は維持する。稼働設定への予算記入、再起動、T-921の再送は行っていない。訂正後の検証証拠は `target/validation/execution-host-config/` に分け、前候補の成功を訂正後候補の検証済みとして扱わない。

訂正後はroot `cargo check`、共通reader/型2件、Workdir host予算3件、Runtime設定/テンプレート3件、CLI client設定8件、共有CLI引数9件が成功した。最後の2 suiteは2ケースが重複するため、実行25件・固有23件であり、件数を水増ししない。format・命名・差分検査も成功し、Server関連2ファイルはHEADとの差分がないことを確認した。共有CLI引数のCargo再実行はbuildディレクトリのロック待ちで110秒のscope上限となり、本体未到達だった。同じソースで直前にビルドしたテストartifactを直接使って9件を実行した。artifactとsourceの識別・コマンド・時間・実行順序は同ディレクトリの `result.json` に記録する。

追加のbuild待ちは行わず、共有CLI library側の権限別3件、rustdoc生成/doctest、crate全体・標準suite全体、実systemd実行suiteと製品E2Eは未実行である。Cargoロック待ちの上限到達は環境上の競合であり、製品テストのfailureやbaselineでの実再現とは区別する。現在の実装に対して設定ファイルを作成・編集したのは一時テストrootだけであり、稼働設定、プロセス、Ticket状態、T-921の操作は変更していない。

## メモリ上限の任意化（未適用）

その後の利用者判断により、有限メモリ上限を隔離の必須条件とする方針を取り消した。systemd scopeによる停止・OOMの波及制御と、使用量の上限設定は別の契約であり、有限予算がないことだけでRuntime起動を拒否する必要はない。上記の有限予算必須という説明は過去候補の記録であり、現候補の運用要件ではない。

現候補では `memory_max` 未指定時に自動上限を算出せず、コマンドscopeを無制限にする。祖先に既存の制限があればその影響は受ける。明示値は引き続き検証・適用し、隔離所属、owner/ancestorのOOM方針、swap方針、後始末と並列数の制御は維持する。無制限の場合にホスト全体のメモリ圧迫まで防ぐ保証はない。

変更4 crateの通常テスト、実systemd scopeの無制限・明示上限・停止回収テスト、root check、rustdoc生成、format・差分・命名検査を実施した。Runtimeの初回テストは復元fixtureの隔離環境不足で失敗し、指定のテスト専用ディレクトリを準備した再実行で成功した。実systemdテストのCargo呼出しはbuild準備中にscope期限に達したため、同じsourceで先行生成したartifactを使って実行した。source識別、件数、時間、初回失敗・再実行・未実施範囲は `target/validation/optional-command-memory/` に記録する。標準suite全体と製品E2Eは未実行。稼働設定の変更、再起動、T-921再送、commit/push/deployは行っていない。

## provider共通の実行枠の削除

利用者判断により、`parallel` 設定とprovider共通の同時実行枠も削除した。あるWorkerのコマンド実行や後始末の不確定を理由に、別Workerのコマンドまで拒否する制御は不要である。隔離と任意のコマンド別メモリ上限、タイムアウト・取消・後始末の処理は維持し、後始末不明時には当該実行の資源を保持する。過去候補の並列数・共有予約に関する記述は現候補の契約ではない。

削除後のroot `cargo check` と変更Rustファイルのformat・差分検査は成功した。crate全体のテストと重点テストはビルド中またはbuildディレクトリのロック待ちで中止し、本体未到達だった。利用者からコミット指示を受け、追加検証を打ち切った。実systemdを含む前候補のテスト成功を現候補の成功とは扱わない。検証範囲とsourceは `target/validation/remove-command-parallel/` に記録する。所有する検証scopeの停止・消滅を確認し、稼働Runtime・設定・Ticket状態は変更していない。
