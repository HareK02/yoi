# T-921 #243：Tools と FS 操作の効率判断

**`bf7d70b9f` で n28・35・44・79 はいずれも U → R。** [#239 の旧145行](inventory/review-coverage-fc9a1488a.json)の `rows[].n` を使用。[#241 の追補](README.md)に対するこの4行だけの差分は R +4、P ±0、U −4。[R の基準](review-coverage-fc9a1488a.md)は対象全体で検出すべき故障と接続・準備・入力・待機・重複を判断できたこと。保証の十分性や実行成功とは別で、以下の改善案は未採用・効果未測定。

`crates/tools` と `crates/fs-operation` は `fc9a1488a` から基点まで差分なし。本文・補助処理と履歴を調べ、旧表の06:40:35と[通常 A3](cost241.md)の `inventory.json` で下記 binary の名前・選択名集合の一致と重複なしを確認。A3 は `a580273b4`（基点との差は報告3文書）、Linux、準備済み、16並列。`target/normal-tests/2026-12-16T11-37-22.713Z-cb48b208-0306-4662-aac2-d6bc1a78757d/` の `summary.json` の `inventoryRef`・実行名と各 stdout の結果を shard ごとに照合した。新規 build・試験なし。

| n・論理対象 | binaryIndex | 選択 / 成功 / ignored | A3 プロセス経過（秒） | 処置 |
|---|---:|---:|---:|---|
| 28 `tools/tools[lib]` | 23 | 127 / 127 / 0 | 1.086（4本の和） | 同一パスの待機を仮想化候補に。取消・回収の故障注入は維持 |
| 35 `tools/integration[test]` | 28 | 44 / 43 / 1 | 2.983 | 登録・準備の重複を削減候補に。実画像境界と実子の証拠を分離 |
| 44 `tools/edge_cases[test]` | 46 | 10 / 10 / 0 | 0.074 | 実 FS を維持。長行は判定補強が先 |
| 79 `fs-operation/fs_operation[lib]` | 57 | 65 / 65 / 0 | 0.046 | 取消入力に削減余地。差替え・探索の負例は維持 |

7本で失敗・timeout なし。起動込み、外側 build・列挙は別。shard 内の並行性もあり、個別ケースへの時間の帰属や通常全体からの短縮量は分からない。n28 は検証ツールの `tools/unit` ではなく、n79 に別 binary の `list_pagination` は含めない。

## n28 `tools/tools[lib]`　U → R

以下 `crates/tools/src/`。**実子を起動せずに作れる異常と、実際の起動・停止を必要とする n35 は代替関係にない。**

- `bash/tests.rs:134–` の `fixture_with_output` は一時 root の Local session を持つが、開始・出力・取消は制御した Provider。仮想時計で無出力601秒の継続、schema と期限値の一致・不正値で開始なし、観測停止時の再起動なし、開始受理中の呼出元消失後も取消・終端までを検査。`c5793b21c` の `tests/immediate.rs` は即時空ページを返すため、応答を遅らせる前者では隠れる過密ポーリングを検出する。カーソル据置きから両出力への遷移、future 破棄と明示取消の各後に読取りが止まることを残す。601秒は実待ちではない。
- `4872cf2aa` の `bash/cleanup/tests.rs:159–` は `Fixture::start` ごとに隔離した root・実行登録・保存済み先頭3 byte を用意し、実 `CommandGuard` の Drop → 取消通知 → drain 解放と仮想時計で検査。取消失敗・期限でも終端を確認できる逆例、受理後の provider／sequence／cursor／保存位置／終端メタデータ異常で残る prefix の差、終端未確認と収集不完全、古い nonce が後続登録を消す故障は別。状態を使い回さない。ここで証明するのは登録解放と証拠の扱いで、OS の子回収ではない。
- `bash_output.rs` は親子での予約・失効、実行中と完了後の有効期限、破棄・件数追出し・再回収、受信量不一致と収集不完全を分離。時間経過は仮想、予約枠充足と実バイト上限超過は別。`read.rs` の保持出力は attachment なしで2001行と不正 UTF-8 の展開を通し、2000行と64 KiBの制限を確認。通常ファイルの番号付け・256 KiB、履歴・範囲・欠落、混在 source の schema と生 JSON 拒否では代用できない。
- `checkout_tests.rs:14–89,211–410,614–1093` は `Fixture::native` が世代・validator を実観測し、`normal` と router・Tracker を共有。双方向の既読、行数・変更量、別名と再接続、validator と hash の独立した陳腐化、重複作成・引数上書き拒否、検索3表示と型付きパスを検査。`1b756c763` 後は登録側の相関参照も検査して本文を比較する。List の101ファイルは既定100で続きが出て上限指定で収まる最小差。実ディレクトリと別 attachment は残し、不正な続き・範囲外ページ・探索後の変更・先読み禁止は既に `ListProvider`、拒否コード・不明結果と相対パスは局所表。削るなら `normal` が呼出しごとに先頭から生成する定義を同一 fixture 内で再利用し、実観測は省かない。
- `lib.rs` の読取専用時の公開名、`edit.rs`・`write.rs` の実ファイル更新／未読・非一意・外部変更拒否、`StatErrorSession` の未発見だけ作成・他の失敗で再試行も書込みもなし、同一 batch の順序と失敗後の解放は登録名だけでは守れない。`tracker.rs` の正規化・別名隔離・hash 更新・LRU は小入力。**`:596` の等価パスで実時間10 msの timeout を待つ負例**は停止時計で期限まで取得不可・待機取消・先行解放後に再取得を残す案。別ファイルの100 msは成功の上限で固定待ちではない。`:581` 付近の変化量は通常加算だけで、名前にある飽和は未検出。
- `view_image.rs:302–` は署名と不正なチャンク属性・偽 hash・途中の版変更を分離。`ffaaf2ecb` で汎用読取の16 MiB成功／上限1 byte不足を不変応答に移し、実 Local は1 MiB＋1と空入力に分担済み。全量 hash の反復を戻さない。`error.rs`・`failure.rs`・`workdir_audit/tests.rs` は重複キー、再試行可否・秘密非露出、深さ／エスケープ後予算、二次障害で主結果や添付を失う故障、並行呼出し間の receipt 混入を小さい入力で検査し、実通信不要。
- `web.rs:1826–` は問い合わせ・IP制限と navigation 切詰めを局所で、`960a1b436` の許可前後の秘密読取・DNS・redirect 先への接続なしを観測用実装と未接続 listener で検査。許可後も private・応答量の制限を残す。Brave のヘッダ／query、redirect、HTML 本文・fallback・リンク、2ページ PDF・不正 PDF・非対応形式、出力切詰めは loopback。リンク過多など抽出だけの行は `serve_once` を介さず直接比較する候補。相対 URL、Content-Type、出力メタデータとの接続は残す。`read_request` は単発 read でヘッダ完結を保証せず、捕捉系は上限付きで終端まで読む方が先。

## n35 `tools/integration[test]`　U → R

以下 `crates/tools/tests/integration.rs`。n44 と共通の `common/mod.rs` は環境を起動せず、`ExecutionFailure` の JSON から domain・classification・error_class・mutation を検査する。両 target の `Registry::new` は全定義を即時生成し、`setup` ごとに一時 root・書込 scope・Local session・Tracker・出力 view を作る。**共通化だけではこの反復は減らない。**

- `:225,1558,1570` は同じ `setup` を繰り返し、ソート後の一覧、登録順、各名の存在を検査する。`:1558` の順序付き完全一致だけで欠落・余分・重複・大小文字まで判別できる。名前ごとの診断と `:233` の説明・schema 検査を同じ登録結果で行う候補。`:251` の optional alias の schema は `:262` の説明再帰検査と同様、空 router で定義でき、`setup_routed` の2 root は不要。一方、曖昧・未知・空、detach と同名同内容での再接続、読取専用への書込み拒否は実際の attachment 集合を変えて残す。
- `ScopedRegistry::new/close` と `:455–885` は broker・lease、異なる cwd と同名の囮で、検索結果を再び Read/Edit できるか、Bash の cd が後続へ漏れないか、別名の既読・権限へ逃げないかを見る。親に許可され子に不許可の絶対パス、既読後に同じ内容の外部ファイルへリンク差替えは、単なるパス構文・hash 不一致で拒否されては検出できない。Bash 専用行の画像・画像の囮は省ける。`:1382–1642` の通常登録経由の読書き・検索・未読拒否・最近順・実 cwd は、単体の引数表と異なり複数 Tool の状態共有を検出する。
- `:185,1188–1381` の有効 GIF はコメントで長さを合わせる。`05d6da45f` 系のバイナリ読取で、短い応答の不整合と1 MiB＋32の初回後の同長書換えは `ExternalValidatingSession` の別注入。4形式の実添付、委譲時の表示パス、直列化往復、10 MiBちょうどの全バイト一致と＋1の `read_limit_exceeded` も別。**計測優先箇所**：`tools/src/view_image.rs:86–` → `workdir/src/local.rs:2128` → `fs-operation/src/local.rs:224–` は1 MiB要求ごとに元ファイル全体を hash する。境界成功だけで静的には10回×10 MiB。物理 I/O 量や実測時間ではない。超過用の再書込みは末尾1 byte追記で足りる。n28 の代替応答だけに寄せると、実 provider 経由で上限まで添付できる証明を失う。
- `output_fixture`（`:1643–`）は実 session・Bash・保存 view。非ゼロ終了と生バイト、4 MiBを跨ぐ UTF-8、親子同時実行と revoke、両出力の通知後の取消、force close の結果不明後に Cancelled を待って再使用、期限後の両出力保持を分ける。`11dd53f73` で期限試験は両 stream 確認後に仮想で1秒進める。5秒は監視上限。`:1936–` は開始応答とページ／終端応答を落としても副作用1回・20万 byteの重複なし。`:1988–` の5段階は実際の pipe 故障でなく収集メタデータの差替えなので、実子を代表例に絞り残りを同じ保存・相関・部分出力検査付きで制御応答に移す比較候補。
- `e27ca1103` の対照は、通常の SIGKILL と exit 137 だけで OOM としない `:2077` と、`integration/systemd.rs` の materialized／pinned external 両 root で実 HTTP・systemd の根拠、回収と再利用を確認する正例。後者は前提付き **ignored**。本文の判断には含めたが A3 で実行も時間寄与の確認もない。

## n44 `tools/edge_cases[test]`　U → R

`crates/tools/tests/edge_cases.rs:33–` の10件は各回独立した `setup`。子起動・時刻待ちなし。**単なる文字列変換へ移さない。** 日本語ファイル名での Write → Read、既読後の絵文字を挟む置換結果の再読、Unicode パターンの Grep はそれぞれ入口が違う。深い親の新規作成、ディレクトリ読取拒否、空ファイルの0行と Edit 拒否後の空内容も実状態が必要。

- `:81,130,207` は別 root の既存ファイルへのリンク、リンク先欠落、直接の範囲外絶対パス。`e9dbffd1f` で未読拒否でも通った旧 Write 判定から、Read の `symlink_out_of_scope`、Write の `out_of_scope` と外部内容不変へ。切れたリンクは `broken_symlink`・修復案・実パス非表示を検査。外部ファイルを省くと別の原因になる。n35 の既読後の差替えとも別。
- `3d0d5ffe8` 由来の `:188` は改行なし1 MiBを用意しても `summary.contains("1 line")` のみ。`tools/src/read.rs:167–222` と `fs-operation/src/text.rs:162–` は部分行も1行に数える。行数だけでは誤って短い本文でも通る。範囲・全1行、本文の番号と切詰め表示・上限を確かめ、256 KiB＋1へ縮める案。1 MiB自体を境界とする検査ではない。登録の遅延化よりこの補強を優先する。

## n79 `fs-operation/fs_operation[lib]`　U → R

以下 `crates/fs-operation/src/`。**容量値の変換は FS 不要だが、計測する対象の同一性は実 descriptor で守る。**

- `025057f86` の `capacity.rs` は十進文字列・JSON 安全時刻・積と変換の overflow、予約領域と inode 不明／枯渇を値と合成 statvfs で分ける。`checked.rs:117–,385–` は pin 時の検査後、取消検査の3・4回目でディレクトリを退避してリンクに替え、計測前と後の `confirm` がそれぞれ拒否し副作用なしとなるかを見る。同じエラーでも片方を削れない。注入位置は呼出し回数に依存するので、検査追加時には段階を再照合する。
- `checked.rs:411–` の保存直前・読取中の名前交換、同じファイルの内容更新、作成後の親観測、同じ inode を hard link で見せる親交換は別。元と置換後の内容、古い bytes に新 validator を組み合わせないこと、作成前後の効果の有無を守る。`lib.rs:823–981,1360–` の認可後の open／stat／list 交換、作成競合で他者の内容保持、root 改名後も固定先に書く試験とは観測点が違い、可変 root を共用しない。
- `lib.rs:710–` は `4cab47d49` で Barrier と同一 mutex 下の開始・取消条件に変更し、通知取りこぼしを防いだ。`local.rs:85,126` の2回目の検査は open 後だが**最初のデータ read 前**。128 KiBの書込みは現在の Interrupted 検出には不要で小ファイル化可能。部分読取後を主張するなら16 KiBバッファを越す入力と次反復での注入を残す。Barrier／Condvar 自体には期限がなく、到達しない回帰の診断用に待機上限も検討。同期を sleep に戻さない。
- `7a96c4213` の `ignore_tests.rs` は `Access` が open・列挙を記録し、無視配下を開かないこと、拒否・リンクされた規則の無効化、中断の非再試行を確認。ファイル量・行長・累積量・祖先深さは異なる予算で、大きい見掛け長は `set_len`、深さはパス合成。通常探索と descriptor 探索の比較、入れ子リポジトリ、許可された Git marker の有無と外部参照禁止は残す。`traversal_tests.rs` の拒否先へ降りない検査、`walk.rs` の全件除外でも件数消費・取消、`search.rs` の2つの Cursor で3 byte共有は別の失敗を検出する。
- `lib.rs` の直操作の連鎖・バイナリ範囲と版固定、Glob/Grep の直接指定と兄弟非混入、隠し・無視対象、リンク・欠落・特殊ファイル、フィルタと3表示、文脈・複数行・上限は小さな実ツリーを使う。`4511d4f8a` 系の `text.rs` は schema／重複キー・置換とバイト算術・UTF-8・行番号をメモリで比較し、巨大長は数値だけ。`local.rs` で同様の拒否を通す理由は CAS 優先、元内容不変、provider 診断・hash と行継続／バイト切断の区別。上位に入力表を移す必要はない。
