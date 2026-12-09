// Generate a new report once. Refuses to overwrite an existing report.
const fs=require('fs'),p=require('path');const out=__dirname,base=p.basename(out),dest=out+'.md';const r=n=>JSON.parse(fs.readFileSync(p.join(out,n)));const t=r('timing-summary.json'),c=r('coverage.json'),a=r('artifact-summary.json'),cache=r('local-cache-summary.json'),cpu=r('timing-extra-summary.json'),inv=r('dependency-inventory.json'),extra=r('additional-summary.json'),experiments=r('fixed-feature-graph-experiments.json');const b=x=>'`'+x+'`',n=x=>Number(x).toFixed(2),MiB=x=>n(x/1048576),GiB=x=>n(x/1073741824);const table=(heads,rows)=>'| '+heads.join(' | ')+' |\n| '+heads.map(()=>'---').join(' | ')+' |\n'+rows.map(row=>'| '+row.map(x=>String(x).replaceAll('|','\\|')).join(' | ')+' |').join('\n')+'\n';
const chain=t.terminal_observed_chain.map(x=>x.name+(x.target.includes('(run)')?'(build run)':x.target.includes('build-script')?'(build compile)':x.target.includes('(test)')?'(lib test)':'')+' [unit '+x.i+']').join(' → ');
let text=`# 依存・ビルド時間・既存生成物監査（2026-12-08）

## 0. 結論

**測定は \`cargo test --timings --no-run\` で、テストケース実行時間は含まない。\`lib test\` はテスト用バイナリのコンパイル／コード生成／リンクを行うビルド単位であり、そのテストケースを実行した時間ではない。388.90秒もこのビルドunitの経過時間で、内部の各工程は未分離である。**

\`--no-run\` でもビルドに必要なbuild-scriptの実行や、コンパイル中のproc-macro展開は起こり得る。「テストケース未実行」と「ビルド中にプログラムを一切実行しない」は異なる。

**最大の観測ボトルネックは「外部依存を大量に順次コンパイルすること」だけではなく、巨大なテスト用バイナリのビルドunit、とくに yoi-workspace-server のlib testのビルドです。** 既存測定は **${t.wall_seconds}秒（9分54.8秒）、${t.units} unit、${t.unique_name_versions} crate/name-version**。最長unitは **388.90秒**、205.86秒から594.76秒まで実行され、最後の221.13秒はCargo active unitが1です。

- まず **test profile/codegen・ビルドunit境界のコストを比較し、将来は別計測の実テスト実行時間も併せて評価**し、巨大test unitの構造・日常の検証対象を見直す。次に **debug/symbolの大きさとlink/codegenの内訳**を測る。依存件数削減だけを先に目標化しない。
- 既存targetのファイルlogical sizeはhardlink除外後 **${GiB(a.totals.logical_bytes)} GiB**。deps内test/bin系 **${GiB(a.categories['executable-test-or-bin'].logical_bytes)} GiB**、example実行物 **${GiB(a.categories['example-executable'].logical_bytes)} GiB** が大きい。最大test ELFは${MiB(r('elf-section-summary.json')[0].logical_bytes)} MiBで、debug section ${MiB(r('elf-section-summary.json')[0].debug_section_bytes)} MiB、symbol/string table ${MiB(r('elf-section-summary.json')[0].symbol_string_table_bytes)} MiBを含む。
- 外部依存では **SQLite native build 55.78秒、AWS-LC native build 37.44秒、Wasmtime/Cranelift/wasm tooling群**が目立つ。ただしSQLiteは今回の終端unblock鎖には出ず、AWS-LCは出る。単純な時間順の削除は適切でない。
- 全件表はroot lock **723件**。正規offline treeのdefault選択 **574件**は既存timingsのname/version集合と一致し、969 unitのfeature集合も現在treeのいずれかのvariantと一致。ただし **採取元commit/tree/dirtyは不明**。一致から同じソース・同じflagsだとは結論しない。
- 不使用候補のdirect宣言は見つかったが、**unused断定は0件**。比較案は未実装・未ビルド。削減率・walltime短縮量・最終binaryのcrate別寄与は実証していない。

本調査はローカルの調査スクリプトとレポートのみ作成した。build/test/check/bench、clean、依存download/update/install/network、削除、サービス/cache操作、commit/push、Ticket/MR/Flow作成は行っていない。元HTMLは変更・複製・JS実行していない。

## 1. 入力・来歴・再現条件

### 1.1 最初に読んだ指定ファイル

${table(['項目','観測値'],[
['Workdir / 入力',b('yoi-origin / '+t.input)],['size',t.size+' bytes'],['SHA-256',b(t.sha256)],['mtime（UTC）',t.mtime],['birth / ctime（UTC）',t.birthtime+' / '+t.ctime],['hardlink数',t.nlink],['埋込build start',t.html_summary['Build start:']],['HTML profile',t.html_summary['Profile:']],['Fresh / Dirty / Total',t.html_summary['Fresh units:']+' / '+t.html_summary['Dirty units:']+' / '+t.html_summary['Total units:']],['jobs / CPU数 / max active','24 / 24 / 26'],['rustc',t.html_summary['rustc:']],['HTML構造',String(t.html_closed)+'（closing htmlあり）、error-text実要素なし、unit件数一致']])}

生成日時そのものを示す独立フィールドはない。**ファイルmtime/birthと埋込開始時刻＋walltimeは18:16:35 UTC頃を示すが、これをソース同一性の証明にはしない**。HTML末尾が閉じていて全969件あるため途中切断の徴候はない。ただし元cargo実行のexit logはないので「cargo exit 0」「全テスト合格」は未確認。ユーザー申告コマンドは ${b('cargo test --timings --no-run')}。HTML自体は完全argvを保存しておらず、${b('--workspace')} / ${b('-p')} / flagsの指定有無は不明。指定されたno-run測定にはテストケース実行時間を含まない。テストケース実行時のtrybuild内部コンパイルやguest側buildも今回の測定範囲外で、その時間は未測定。

出典: HTML **178–205行**のsummary、${b('UNIT_DATA')} **8970行**、${b('CONCURRENCY_DATA')} **34498行**、${b('CPU_USAGE')} **42804行**、${b('DURATION = 595')} **8969行**。グラフ595秒は描画用丸め値で、集計walltimeは594.8秒、最終unit終了594.76秒を使用した。${b('timing-summary.json')} と ${b('initial-observation.txt')} に値を保存。

### 1.2 現checkoutと履歴への限界

- branch: ${b('dogfooding')}
- HEAD: ${b('2d41d7687ff5d9573c10640b49061a3c440a87f2')}
- tree: ${b('0cf8985903bb770880557b2b9e485c5083e68aff')}
- 開始時git statusはclean。追加物はこのレポートと同名付随ディレクトリのみを想定し、最後に ${b('verification.json')} / ${b('final-observation.txt')} で再確認する。既存dirty・ユーザー成果の書換えはしない。
- 現在のcargo/rustcは ${b('current-toolchain.txt')}。現在の ${b('RUSTC_WRAPPER=kache')} とrepo ${b('.cargo/config.toml:2')} は確認したが、過去採取時のwrapper命中、cache温度、環境・flagsは未確認。Fresh 0はCargoが969 unitを実行対象にした意味であり、**wrapper内部cache missまたは冷buildの証明ではない**。
- 現在の関連環境だけをwhitelist保存: ${b('current-build-environment-whitelist.json')}。環境全文やcredentialは保存していない。外部/home設定・registry source/cache、別Workdirは開いていない。
- 53 tracked manifest、4 lock、repo configのsize/hashは ${b('manifest-inventory.json')} / ${b('input-hashes.json')}。外部ソースのmanifest情報は正規cargo metadataが返した内容のみ使う。

### 1.3 コマンド・負荷・失敗の記録

${table(['情報取得','結果とローカルlog'],[
[b('cargo metadata --offline --locked --format-version 1'),'exit 101、0.419秒。mach2 v0.4.3が未取得でoffline拒否。'+b('metadata.stderr / metadata.command.txt')],
[b('cargo metadata --offline --locked --format-version 1 --filter-platform x86_64-unknown-linux-gnu'),'exit 0、0.339秒。'+b('metadata-linux.json / metadata-linux.command.txt')],
[b('cargo tree --offline --locked --workspace --target x86_64-unknown-linux-gnu -e normal,build,dev --prefix depth'),'exit 0、0.237秒。'+b('tree-linux.txt / tree-linux.command.txt')],
[b('cargo tree ... -e features --prefix depth'),'exit 0、0.247秒。'+b('tree-features-linux.txt / tree-features-linux.command.txt')],
[b("cargo tree --offline --locked --target x86_64-unknown-linux-gnu -e normal,build,dev --prefix depth --format '{p}|{f}'"),'exit 0、0.316秒。'+b('tree-default-features-linux.txt / .command.txt')],
[b("cargo tree ... -e normal,build --prefix depth --format '{p}|{f}'"),'exit 0、0.264秒。'+b('tree-normal-build-default-linux.txt / .command.txt')],
['静的timing抽出、inventory/照合','付随'+b('*.command.txt / *.log')+'（対応表はREADME、analyze-timingsはtiming-analysis）。30–120秒の有限timeout、実際はいずれも数秒以内、timeoutなし。'],
['既存target metadata走査','exit 0、1.419秒、7432 path/7333 inode、errors 0。'+b('artifacts.command.txt / artifacts.log')],
['local cache metadata走査','exit 0、1.101秒、5666 path、errors 0。'+b('cache-and-features.command.txt / .log')],
['4 ELFのreadelf --section-headers / server --dynamic','exit 0、0.034 / 0.002秒。'+b('elf-sections.* / server-dynamic.*')]
])}

全metadata/treeのtimeout上限は60–90秒。収集スクリプトは単一thread、主走査は ${b('nice -n 15 ionice -c 3')}、重いartifact本体はhash/全読出ししていない。timingsと少量のsource/depfile/fingerprint/ELF headerのみ読む。${b('python3')} は未導入(exit 127)だったので既存Nodeに変更し、installしなかった。補助console表示のNode構文エラー1回は集計結果を変更せず修正し、記録対象本体はexit 0。初期ツール記録は ${b('commands-notes.txt')}。

同diskはext4。20:16:24 UTCの保存snapshotでは空き139,754,668,032 bytes、20:28:39 UTCでは142,796,394,496 bytesだった（別作業を含むglobal値）。**この変動は本調査の使用量・解放量を表さない**。${b('initial-observation.txt / disk-mid-observation.txt / final-observation.txt')}。T930/T942のWorkdir/プロセスは操作していない。

## 2. 全件coverageと依存の読み方

${table(['集合','件数','意味'],[
['root Cargo.lock',c.root_lock_packages,'workspace 47 / registry 676。外部git/pathはroot lock中0。全行をinventory化。'],['tracked Cargo.toml',c.manifest_count,'47 member＋root＋3 standalone guest＋2 template。memberは全件metadata照合。'],['全lockfilesのpackage出現',c.all_lockfile_entries,'root723＋3 guest lock計117。guest分は別lockfile名前空間で保存しroot graphに混ぜない。'],['metadata Linux package / node',c.metadata_packages+' / '+c.metadata_resolve_nodes,'optional/弱いfeature転送等で実buildより広い解決graph。'],['lock-only（Linux metadataにない）',c.lock_only,'主に他platform等。完全cross-platform metadataはoffline不足で未確認。'],['tree --workspaceで選択',c.reachable_any,'e2eを含む現在Linux graph。'],['tree default-membersで選択',c.reachable_defaults,'46 default member。e2e以外の既存timings package集合と一致。'],['default normal/build tree',c.normal_build_reachable_defaults,'devを除く別treeから確認。37 packageはdefaultのdev追加で現れる。'],['timings対応package / 全unit',c.timing_inventory_packages+' / '+c.timing_units,'全969 unit対応、未対応0。528外部＋46workspace。'],['未測定package（timingsなし）',723-574,'metadataにあるがdefault treeにない72（e2eを含む）＋lock-only77。Fresh unitとは区別。'],['direct宣言',c.direct_declarations,'normal537 / dev128 / build7。527はworkspace継承。optional24、default-features=false33。'],['重複name group',c.duplicate_name_groups+' lock / '+c.duplicate_name_groups_selected+' selected','全version・source・逆依存を保存。件数だけで統合可能とは判定しない。'],['source footprint測定',c.source_sizes_known,'workspace47のtracked package-dirのみ。676外部sourceはscope外でunknown。'],['artifact対応package',c.artifact_packages_measured,'574測定 / 149 unknown。対応不可inodeは別枠。']
])}

**metadata graphの645 default到達と、実際のtree 574を混同しない。** とくにWasmtimeのWinch、termwiz/termion、quinn、ssh-keyのRSA/ECDSA関連の一部はmetadataに現れても今回のtree/timingsにない。${b('coverage.json')} の ${b('*_metadata_upper_bound')} は旧上位集合を保持した診断列、${b('reachable_*')} は後段で正規treeに照合した選択列。

### 保存データの役割

すべてこのレポートと同名の ${b(base+'/')} 以下。JSONはnullでunknownを表す。CSVではunknownの数値は空欄になり、status/reason列で理由を示す。**0Bとは区別する**。

- **${b('dependency-inventory.json / .csv')}：723 package全件**。canonical packageID（metadataにある646件）、name/version/source、workspace内外、lock出典行、選択集合、direct/推移、利用元workspaceと最短到達理由、逆依存、purpose、必要性、feature定義・実tree feature variants、macro/buildscript、全timing ID/累計・最大・終端鎖参加、source/artifactサイズ・理由、最終binary寄与unknownを保持。
- metadata未収録77件のIDは ${b('lock-only:name|version|source')} という**監査用IDでありCargo canonical packageIDではない**。解決graph/host条件を推測で埋めていない。
- **${b('direct-declarations.json / .csv')}：672宣言**。alias、req、normal/build/dev、target cfg、optional/default/要求feature、workspace継承、manifestとworkspace定義行、利用コードのtoken出典。workspace宣言のrename aliasは0、target条件付きはsession-storeのlibc（Linux/Android）。外部renameは ${b('all-dependency-declarations.json')} に元aliasを保存。
- **${b('all-dependency-declarations.json')}：4772宣言 / ${b('feature-origins.json')}：646 package**。要求元、default、optional、feature転送（${b('dep:')} / ${b('?/')} 等）、逆依存・workspace根を追える。宣言されたtarget条件と実際のhost/target active contextは同じではない。
- **${b('resolved-edges-linux.json / .csv')}** はmetadataのnormal/build/devとcfgを保全。${b('tree-default-edges.json / tree-default-packages.json')} と公式feature treeは現在選択された辺・packageの証拠。tree depthからの辺には区別可能なmetadata kind候補を添え、host/target別の完全unit graphとは呼ばない。
- **${b('timing-units.json / .csv')}：969件**、${b('timing-unit-package-map.json / .csv')}：969件。${b('i')} をidentityとして同一crateの重複compile/test/buildscript/feature差をまとめ落とさない。HTMLにはsource IDも明確なcompile kindもなく、${b('mode')} は全てliteral ${b('todo')}。name/versionの一意照合でpackageIDに接続した。macro/buildscriptはhost推定、一般libはhost/target不明と明記（今回の両tripleは同じ）。
- **${b('all-lockfiles-packages.json / .csv')}**：4 lockすべての840出現をlockfile＋行と共に保存。standalone guestのsource/current解決・全featuresは再取得しておらずunknown。templatesはmanifestのhashを保持するがroot resolved graphの依存として数えない。
- **${b('artifact-files.json / .csv / artifact-inodes.json / fingerprints.json')}**、${b('local-cache-files.json')}：各path・inode・hash variant・profile hash・mtime・対応根拠。binary本体のコピーはない。

必要性の判定は「core製品接続を確認」「テスト専用宣言」「機能限定」「代替検討」「未確認」を区別した。662/672宣言に語彙接続の出典があるが、変数名・macro・test・commentもあり得るため**全662を意味論的に精読したとは言わない**。transitiveは選択辺・親依存とworkspace到達経路を必要理由に使い、723 crateすべてを深く精読したとは主張しない。各宣言からの参照がない10件もunused確定ではない。

## 3. timings: 何に時間がかかっているか

### 3.1 全ビルドunit内訳（test分類もテストケース実行時間ではない）

${table(['分類（target labelで判別）','unit数','unit elapsed秒の和'],Object.entries(t.categories).map(([k,v])=>[k,v.units,n(v.unit_seconds)]))}

lib-or-proc-macro 657件の内、metadataのproc-macro targetと対応するmacro compileは **42件 / 73.09 unit秒**（他の分類と重複する補足であり再加算しない）。${b('timing-proc-macro.json')}。macro利用先の展開コストはcaller frontend側に含まれ、macro crate自身の73.09秒だけがmacroの総影響ではない。

workspaceは219 unit / 2255.25 unit秒、外部は750 unit / 870.60 unit秒。**全unit elapsedの和3125.85秒はCPU秒ではなく、594.8秒への寄与でも、独立に削れる時間でもない**。parallel・pipelining・native子process・wrapper等が重なる。

613 unitでfrontend計744.67秒、codegen計332.09秒のsectionがあり、356 unitはsectionsなし。**link独立sectionは0件**。とくにlib test 388.9秒はfrontend/codegen/linkを分離できず、「388.9秒のlink」とは断定しない。codegenの範囲にもlinkを独立計測した証拠はない。test/bin/exampleはテスト用/通常バイナリ等を作るビルド時間で、テストケース実行時間ではない。

### 3.2 長時間ビルドunit（lib test＝テスト用バイナリのビルド、ケース未実行）

ID983を原HTMLで再照合: 表248–252行、埋込データ34433行以降。\`target = " yoi_workspace_server \"lib\" (test)"\`、\`mode = "todo"\`、\`duration = 388.9\`、\`sections = null\`。独立した\`kind\`フィールドはない。\`mode\`をtest実行モードとは解釈せず、lib/testの識別はtarget表示と指定no-run条件に基づく。**コンパイル・コード生成・リンクの時間配分は不明で、389秒をいずれか一工程やケース実行に割り当てない。**

${table(['unit ID','crate / target','start秒','elapsed秒'],t.top_units.slice(0,18).map(u=>[u.i,b(u.name+' '+u.version+(u.target||' lib')),n(u.start),n(u.duration)]))}

### 3.3 観測されたビルド終端unblock鎖と並列度（テスト実行の鎖ではない）

最終unit: yoi-workspace-server lib test (ID983)、205.86–594.76秒。unblocked/rmeta辺762本を静的に読み、rmeta辺では**frontend終了offset**、通常辺ではunit終了offsetを使用。得られた最長観測release鎖は **592.52秒**。丸め0.01秒、初期立上り1.04秒と小さなschedule gapを別扱いにしている。

${chain}

完全な依存DAG・全slack・CPU競合を持たず、**これは実測のunblock因果の参考鎖であって厳密なcounterfactual critical-path短縮見積りではない**。鎖に出ないcrateの変更が影響しないとまでは言えない。${b('timing-unblock-edges.json')} にrelease時刻/gapと通常/rmeta種別、${b('timing-summary.json')} に全鎖を保存。

- CONCURRENCY 1384 sampleの左step積分: active-unit秒3125.85、平均active **5.26**、max26、max waiting74。
- active<4の区間計382.82秒、active=1計221.13秒、waiting>0は45.37秒。waiting-unit秒1827.78は「1827秒のwalltime待ち」ではない。inactiveも単なる未完了unit総数としてCPU idle時間に換算しない。
- 373.63秒で他unitが終わり、594.76秒までID983のみがactive。jobsを24より増やすだけでこのtailが消える根拠はない。
- CPU_USAGEは1442 sample、Cargo表示gaugeの時間加重平均 **69.98%**、同tailは **69.45%**（測定範囲内）。**active=1は1 coreだけ使用の意味ではない**。rustc内部並列・native子処理・他host負荷をこのデータでは分離できないため、低active数からCPU遊休やI/O bottleneckは断定しない。

${b('timing-current-feature-comparison.json')} で969/969 unitのfeature集合が現在treeのvariantと一致した。これは検証可能な補強であって、元ソース/profile詳細/flags一致の代用ではない。

## 4. 容量: source・生成物・最終binaryを分ける

### 4.1 測定方法と限界

- 既存 ${b('target/')} を一度だけstat走査し7432 pathを7333 inodeに集約。**1,536,584,957 bytesのpath重複をhardlink除外**。同じinodeは1回だけ数えた（${b('yoi-server')} とdeps側alias等）。symlinkは追わず、errors 0、予算打切りなし。
- logical sizeはファイルの見掛け長。allocatedは ${b('st_blocks * 512')} のinode割当量。directory自身のblock等は含めない。ext4を観測したが、共有extent等の物理専有量をFIEMAPで検証していないので**以下をdiskの排他的物理使用量とは呼ばない**。hardlink以外の共有blockの有無は未確認で、unique physical bytesは未測定。
- package帰属はlocal depfile冒頭8KiBのsource path（一致source自体は外部でも開かない）、fingerprint hash、build dirの一意name。複数versionで曖昧なものは候補/別枠。build-profile/feature/hashの別artifactは実在する別inodeとして保存し、同じunitの費用にまとめない。fingerprintのprofile hashからコンパイルflagsを逆算していない。
- rmetaとrlib内のmetadata、native .oと.aは内容が重なり得るが別ファイルの現存割当量。**「成果物を消したときに全部独立して減る最終binary成分」ではない**。同様にtestbinへ静的にlink済みのライブラリ部分を依存ごとのartifactへ再配分していない。
- targetにincremental配下fileは観測0。これは過去/将来のincremental設定や他Workdirでの容量0の証明ではない。

${table(['主分類（inodeの代表pathで一度だけ計上）','inode数','logical MiB','inode allocated MiB'],Object.entries(a.categories).map(([k,v])=>[k,v.inodes,MiB(v.logical_bytes),MiB(v.inode_allocated_bytes)]))}

合計 **${a.totals.logical_bytes} bytes (${GiB(a.totals.logical_bytes)} GiB)**、inode allocated **${a.totals.inode_allocated_bytes} bytes (${GiB(a.totals.inode_allocated_bytes)} GiB)**。package対応 **${GiB(a.attributed.logical_bytes)} GiB**、別枠 **${MiB(a.unattributed.logical_bytes)} MiB**。別枠にはfingerprint等の小ファイルと、同一帰属を安全に確定できない実行物等を含む。カテゴリ ${b('executable-test-or-bin')} を全てtestbinとは呼ばない。個別fingerprint ${b('test-lib-* / test-bin-* / bin-*')} の出典を保存したが、分類できないものを無理に分割しない。

native .aは6 inode / ${MiB(a.categories['native-staticlib-build-output'].logical_bytes)} MiB。AWS-LC約7.58 MiB、SQLite約2.65 MiB、ring本体/補助、Wasmtime helper、zstd。build scriptのnative compile時間はこれらの最終archiveサイズとは別物。既存serverのNEEDEDにはlibssl.so.3 / libcrypto.so.3があり、OpenSSLのsystem library自体はtarget内サイズに含めず、外部scopeの容量は測っていない（${b('server-dynamic.txt')}）。

### 4.2 ローカルcacheとの二重計上

${b('.kache.local/cache/')} のみmetadataを追加走査（daemon/status/APIは使わない）。logical ${GiB(cache.total.logical_bytes)} GiBのうち、targetと同inodeの613件 **${GiB(cache.hardlinked_to_target.logical_bytes)} GiB**。targetへ足してよい追加の一意inode logicalは **${MiB(cache.additional_unique_inodes_beyond_target.logical_bytes)} MiB**だけ。両範囲のunionは **${GiB(a.totals.logical_bytes+cache.additional_unique_inodes_beyond_target.logical_bytes)} GiB logical**（inode allocated ${GiB(a.totals.inode_allocated_bytes+cache.additional_unique_inodes_beyond_target.inode_allocated_bytes)} GiB）。

${b('tools/kache.toml:4')} のlocal_max_sizeは1GiB、auto_gc等はfalse。cache namespaceのstat合計が1GiB超だからといってquotaの意味/実装bugは断定しない（hardlink参照・管理metadataの扱い・現設定適用時点は未確認）。**cacheを削れば3.49GiB追加回収できる、という解釈は誤り**。hit rate、他Workdirのcache・target重複、global registry compressed cacheは未測定。Workdir隔離を崩す共有targetの導入やcache cleanupを本調査で行っていない。

### 4.3 大きな既存ELFのsection内訳

${table(['ELF','全体MiB','.text MiB','debug sections MiB','.symtab+.strtab MiB'],r('elf-section-summary.json').map(x=>[b(p.basename(x.file)),MiB(x.logical_bytes),MiB(x.text_bytes),MiB(x.debug_section_bytes),MiB(x.symbol_string_table_bytes)]))}

${b('readelf --section-headers')} の既存file header測定。strip/debug=0でこの値がそのままcompile時間/回収可能量になるとは言っていない。line tables、既存std/native code等のdebug由来や過去flagsは未確定。symbol/stringはdebug sectionとは別枠。**どの依存が最終ELFの何byteかは全件unknown**（link map、symbol単位解析、制御差分buildなし）。source配布サイズも別: workspace tracked source footprintのみ測定し、Cargo packageのinclude/exclude後tar圧縮配布サイズは未測定。

## 5. 外部依存の影響と用途

全件の利用workspace・直接宣言/親依存・コード接続はinventory参照。以下は優先判断のための抜粋であり、全件表の代用ではない。

${table(['外部package','unit秒の和','既存対応artifact MiB','終端観測鎖に出るunit'],inv.filter(x=>!x.workspace_member&&x.timing_unit_count).sort((x,y)=>y.timing_unit_seconds-x.timing_unit_seconds).slice(0,24).map(x=>[b(x.name+'@'+x.version),n(x.timing_unit_seconds),x.artifact_size.logical_bytes===null?'unknown':MiB(x.artifact_size.logical_bytes),x.terminal_unblock_chain_units.join(', ')||'なし（非critical断定不可）']))}

用途・必要性の重点確認:

1. **Wasmtimeは未使用依存ではない**。${b('crates/plugin-runtime/src/executor.rs:142–151')} でEngine/async/component/fuel/epochを設定、${b(':161–181')} のcompileはartifact検証から ${b('Component::new')} へ接続する。${b('src/sandbox.rs:5,12,96')} のresource limiterもある。runtime→worker/serverの通常依存に繋がるため「devへ移す」だけでは成立しない。現在すでにdefault-features=falseでcranelift/runtime/std/component/async/threadsへ絞られている（${b('crates/plugin-runtime/Cargo.toml:22')}）。Winchや全default featureを削る提案は今回の実compileには効かない。
2. **SQLiteは実store/transaction処理**。workspace rusqlite bundled/backupを複数storeが継承（root ${b('Cargo.toml')}、全継承行はdirect表）。serverはfunctions、devはhooks追加（${b('crates/workspace-server/Cargo.toml:49,79')}）。native buildを消すためにengineをmockへ替えると本来のschema/transactionテストを失う。
3. **TLSはfeatureの合流が二系統**。reqwest0.13.2はnative-tlsとrustls両方。native側はagen/client/tools/worker/yoi/server、rustls側はapi-macros/workdir/worker-runtime（e2eも）から要求。${b('feature-origins.json')} のreqwest/rustls/opensslで再現。RustlsのAWS providerが早期鎖にある。一方webAuthn系もOpenSSLを必要とするのでreqwestだけrustlsへ揃えてもOpenSSL自体が消えるとは限らない。
4. **ring / ssh-key / WebAuthnはTLSとは独立のsecurity用途**。${b('workspace_signing_identity.rs:20,85')} のring Ed25519、${b('repository_access.rs:22–23,1615–1638,1661–1664')} のSSH key parsing/decrypt/Ed25519限定を確認。${b('crates/workspace-server/Cargo.toml:73,90')} のWebAuthnとテストauthenticatorは認証保全が必要。暗号ライブラリ数だけを理由に置換しない。
5. **HTML/PDF extractionは実製品機能**。${b('crates/tools/src/web.rs:888')} でPDF抽出、${b(':938')} でHTML DOM parseへ繋がる。${b('tools/Cargo.toml:10,15–17')} が入口。機能境界の候補ではあるが削除するとWebFetch結果が変わる。
6. **serde/tokio/futures/http/axum等**はプロトコル、非同期I/O、HTTP接続に多数の実callerがある。default/featureの見直し余地とライブラリそのものの必須性は別。proc-macro（serde/async-trait/thiserror/api-macros等）もAPI生成/deriveに接続し、手書き化には保守コストがある。
7. **dev/build依存も無駄とは限らない**。trybuildはcompile-fail契約、wit toolingはguest生成/ABI検証、serial_testはtest競合抑制。${b('worker-runtime/build.rs:8–29')} は実ランタイムと同じsealed archive readerでbuiltin Profileを検証する。この安全性を捨てて11.06秒のbuild runだけを消す案は採らない。

${b('curated-source-evidence.txt')} と各manifest:行、machine表の ${b('code_connection_evidence')} が確認入口。省略したsourceファイル名は直前に示したcrate配下を指す。具体的にはsandboxは ${b('crates/plugin-runtime/src/')}、signing identity / repository_accessは ${b('crates/workspace-server/src/')}、webは ${b('crates/tools/src/')}、build.rsは ${b('crates/worker-runtime/')}。

## 6. 改善候補の順位（未実装、効果量は仮説）

順位は今回のwalltime/tail・容量への潜在影響と実装リスクを合わせたもの。小さな安全な整理を先に行う工順はあり得るが、「削除可能package数が多い案が先」ではない。以下の検証は**将来案**で、本監査中には1つもbuildしていない。

${table(['順位','比較案 / 具体的変更点','期待する作用と現在の根拠','コスト・リスク / 保全検証'],[
['1','server test最適化を局所比較: root '+b('[profile.test.package.yoi-workspace-server] opt-level=1')+' とopt-level=0、現状維持を比較','388.9秒test unit＋154.39秒通常lib。現manifestはtest package最適化を明示。ただし過去HTMLと同flagsは未証明。no-runだけならopt0が有利な可能性、test実行込みではopt1が勝つ可能性','小。debug/assert/overflow保全。buildだけでなくschema/authority/transaction全testの総所要時間・性能を比較し、安易に現最適化を撤去しない。'],
['2','巨大unitのtest境界と通常開発target選択: server/worker/runtimeのinline test、共通fixtureを見直す','現server.rsは75869行。'+b('src/lib.rs:13,43,57')+'のcfg(test)接続もあり、巨大test frontend/codegenを疑う。日常は影響crate/targetを選びfull graphは残す','中〜大。testを単に多数integration binへ分割するとlink/diskが増える。共通lib/fixture再利用とtest-only import境界を設計、全契約・private状態検証の代替を確認。選択testはfull testと等価とは呼ばない。'],
['3','test/debug profile比較、linker/codegenの計測: profile.test debug=0案、strip等は別軸','最大ELF debug356,127,045B、symbols182,749,659B。容量・link入力圧を減らす仮説。現devはline-tables-only、external debug=falseで既に節約済み','小〜中。backtrace/行番号/デバッガ品質悪化、stripはcompile最適化と別。先にlink/LLVM spanを計測してから同条件比較。linker変更やcodegen-units/LTOを万能策にしない。'],
['4','plugin runtimeをoptional feature/製品ターゲット境界に分離: plugin-runtime→worker/runtime/serverの通常依存入口','固定treeの仮想辺除外では42 package / 175.49 unit秒 / 約473MiB既存対応artifactが別枝になる（短縮予測ではない）。runtimeの巨大testへも型依存が入る','大。default-membersにplugin-runtimeが残れば全体testでは残る。製品機能なしvariantに限定するかtest matrixを分ける。component ABI、fuel/epoch/resource/権限境界を維持。CraneliftをWinch等へ替える案も互換/実行性能を要検証。'],
['5','TLS provider/featureを統一候補比較: api-macros:28、workdir:17、worker-runtime:52、e2e:17のreqwest rustls要求を横断点検','AWS-LC build run37.44秒は観測鎖上。既存ring providerを使うならreqwestのrustls-no-provider＋明示provider設定等が候補。native-TLSのみ統一/現状維持とも比較','中〜大。すべてのfeature起点を揃えないとAWSは残る。OS trust/proxy/ALPN/HTTP2/WebSocket、認証/暗号要件、provider初期化失敗・暗号suite互換を検証。OpenSSL/ringそのものは独立用途がある。'],
['6','dev/build graphの分離と共有検証成果の再利用: '+b('worker-runtime/Cargo.toml:69–76')+' のmanifest/decodal等host依存、guest toolkit、trybuild、テストfixture','37 packageがdev追加。runtime build run11.06秒、macro自身42 compile/73.09 unit秒。host/target両context再compileを減らせる余地','中。sealed archive readerの検証を失わない。ビルド入力hashとrerun-if-changed完全性を守り、検証をtestへ移す場合も出荷前保証とruntime同一readerを保全。compile-fail/guest実行は今回no-run外。'],
['7','SQLite bundled vs system / native cacheを比較: root rusqlite bundledを全継承起点で揃えて外す案、現状維持','native compile55.78秒は大きいが今回終端鎖でない。SQLite archive2.65MiB。現test opt-level2は実行性能目的','中。bundledは再現性/patch/engine一致を保つ利点。system版のSQLiteバージョン/compile options/backup/hooks/functions/transaction契約と配布先互換を確認。削除だけで55.78秒wallが落ちるとは言わない。'],
['8','WebFetch extractionをtoolsのhtml/pdf featureへ分離: '+b('tools/Cargo.toml:10,15,16')+' と '+b('src/web.rs:888,938')+' を境界化','仮想tree辺除外39 package / 38.35 unit秒 / 90.34MiBの既存枝。全機能を使わない製品variantなら有効余地','中。default全機能は維持可能だが全体testでは依存も残る。HTML charset/DOM整形、PDF複数page・壊れた入力・resource制限・結果metadataを回帰比較。'],
['9','Wasm系version alignment: manifestのwasmparser/wit-parser0.244とWasmtime38の0.239、wat/wast0.258系を評価','wasmparser2版の累計56.73 unit秒、wit-parser21.16 unit秒。境界が違うため全量削減不可。0.258 wasmparserはmetadataのみで今回timingsなし','大。外部API型/Component仕様・WIT ABI、security修正、既存guest lockを保全。互換pinやWasmtime更新が必要なら費用増もある。Cargo patchでsemver違反強制統合はしない。'],
['10','TUI/小feature整理: crossterm0.28→0.29候補、ratatui明示features、chronoのdefault起点',''+b('tui/Cargo.toml:16,18')+' のratatui backend default0.29とdirect0.28が二重（合計3.35 unit秒）。chronoはworker:40、lint-common:8がdefaultを再有効化','小〜中。input event/raw mode/terminal resize/scroll/Windowsを検証。ratatuiのcalendar/macros等を単純grepだけで不要にしない。termwiz/Winchを削って速くなる案は今回対象外。'],
['11','不使用direct候補と軽微な重複整理: 下表。sha2はmanifest:19、fs-operation:17の0.10→0.11候補','worker tungstenite0.28両宣言の仮想除外は2 package / 0.42 unit秒 / 3.53MiBのみ。sha2両版合計0.70 unit秒、upstream0.10は残る','小。unused未確定。cfg/macro/reexport/examples/build/test契約を確認してから変更。digest API/暗号hash値の互換を検証。syn1/2、thiserror1/2等を無理にpatch統合しない。'],
['12','cache/Workdir/codegen運用を現状と比較。共有target強制・job増加・cleanupは採用しない','cache-target間2.62GiBは既にhardlink共有。追加一意cache約895MiB。mean active5.26でもCPU gauge70%。targetごとの重複は他Workdir未測定','小〜大。hit/miss、invalidations、peak RSS/IO、同期lock/権限/Workdir隔離を先に測る。1GiB quotaの単純引下げ・auto_gcや回収serviceを勝手に有効化しない。']
])}

### 6.1 低コストのfeature限定実験候補

- **Wasmtime threads**: ${b('crates/plugin-runtime/Cargo.toml:22')} の明示featuresから ${b('threads')} のみを外す比較は、大きなengine置換・optional化より先に試せる。${b('src/executor.rs:148–149')} はWasm threads/shared-everything threadsを実行時にfalseとしている。ただしcompile feature削除によるAPI/Component生成コード/validator挙動差は未検証で、crate件数・時間・容量の削減量は未測定。async/component/fuel/epoch/resource制限と、shared-memory/threaded guest拒否を維持する。
- **ssh-key default**: root ${b('Cargo.toml')} の ${b('ssh-key')} を ${b('default-features=false')}＋必要なstd/ed25519/encryptionへ絞る比較。${b('repository_access.rs:1634,1663')} はEd25519のみ許可するためECDSA compile支援の必要性を再点検できる。ただし暗号化OpenSSH keyの復号・指紋互換を保ち、既存の不正形式拒否・algorithm拒否も検証する。metadataにだけあるRSA/P256群を「今回削れる重いcompile」とは数えない。
- **ratatui/chrono**: ratatuiはdefault=false＋実使用backend/scrolling-regions等を列挙してcalendar/macros/layout-cacheの必要性を確認する。chronoはworker/lint-commonのdefault要求を揃えないと他crateのdefault=falseだけではfeature unionが落ちない。どちらも現在使う機能を黙って削らず、測定差がなければ現状維持でよい。

### 6.2 lexical接続が見つからなかった全10 direct宣言

${table(['workspace','依存','kind','宣言出典'],r('direct-declarations.json').filter(x=>!x.reference_occurrences).map(x=>[x.workspace_name,b(x.name),x.kind,x.manifest_refs.map(b).join(', ')]))}

候補の意味を限定する: workerの0.28 websocket宣言を取り除けるなら0.29側は既存client/runtime経路が残る。tokio-util/tracing/grep-matcher等は別のcallerに残るため、direct行の整理と依存package全体の消失は別。dev行もfeature増幅やmacro生成・test fixtureでの用途を再確認する。${b('grep-regex / grep-searcher')} は実検索機能と接続しているので、matcher直参照がないだけでその機能を削らない。

### 6.3 仮想graph除外の数値は上限見積りですらない

${table(['固定current treeの仮想入口除外','到達から外れたpackage数','その既存unit秒','対応済artifact MiB'],experiments.map(x=>[x.label,x.selected_tree_fixed_graph.count,n(x.selected_tree_fixed_graph.unit_seconds),MiB(x.selected_tree_fixed_graph.artifact_logical_bytes)]))}

${b('fixed-feature-graph-experiments.json')} の後半 ${b('selected_tree_fixed_graph')} が上表。前半はより広いmetadata上の試算なので値が異なる。**いずれも再resolve/compileしていない単純な固定辺除外**。feature union変化、default root変更、他crateへの依存移動、test/link時間、cache/CPU競合を再評価していない。これらの秒をwalltimeから引かない。artifactも既存rlib等の帰属量であり、最終bin差分・実回収量・削除推奨ではない。

## 7. 検証案と未確認事項

将来変更する場合の最小比較計画（以下は将来案。今回測定したのはno-runビルドのみで、実テスト実行時間は未測定）:

1. 同じcommit/tree/dirty、toolchain、target、features、profile、jobs、linker、RUSTFLAGS、wrapper設定とcache状態を明示する。今回の歴史測定と新sourceを無条件比較しない。
2. 最優先のserver test profileだけを1因子ずつ比較し、**no-runビルド時間と、別途実行して測るテストケース実行時間を分離記録し、peak RSS/IO・testbin section容量も比較**を記録。warm/coldは明確に分ける。既存資源を消すことを実験の暗黙前提にしない。資源に余裕がある別途許可された時点で有限timeoutを設ける。
3. test profile/境界の次にlink/codegenを計測。test unitのsections欠落は今回の確実な不足なので、将来のcompiler/link timingで補うまでlinker選択の効果を証明済みにしない。
4. 依存変更案はoffline locked tree/metadata差分から実際に消えたpackage/feature/host contextを確認し、対応する製品caller→結果経路、全関連testを実行する。特にplugin sandbox・TLS/証明書・認証/SSH・SQLite transaction・WebFetch抽出は機能/セキュリティ/実行性能も比較する。
5. 各仮説は単独差分→必要なら組合せで評価する。独立削減可能時間の和を計算しない。現状が速い/安全/保守しやすいなら変更しない。

未測定/未確認を明示:

- timings採取source/dirty/完全argv、元cargo exit、過去cache hitと温度、過去flags、元test実行結果。
- test unitのfrontend/codegen/link別時間、CPUのprocess/child別利用、memory/IO、厳密なcritical-path/slack。
- root lockの他platform解決、guest各lockの現在解決・features。Linux metadata全対象版はmach2未取得で不成功、**別checkoutの結果で代用していない**。
- 676外部source配布/展開サイズ、source tar圧縮後サイズ、外部system/native library容量。scope外のregistry/cacheへ迂回しない。
- final binaryのcrate別正確寄与（全723件unknown）。4 ELFのsection実測は代用ではない。
- hardlink以外のunique physical/shared extent、directory/FS metadata、未対応inode帰属、他Workdir/global cache、cache命中統計。
- 全crateの深い実コード読解、10候補のunused確定、提案の削減率/性能効果/互換検証。提案のbuild/runは未実施。

## 8. ローカル成果の確認と利用方法

${b('data-validation.json')} は監査データの内部整合性（lock全件、969 unit一意対応、sum整合、tree集合、unknown表現等）のチェックであり、Rust testの成功記録ではない。最終の ${b('verification.json')} / ${b('SHA256SUMS')} はレポート・inventory・元HTMLのsize/hash、先頭内容・行数/件数、入力hash不変、Git branch/HEAD/tree/statusを確認する。

再集計の順序（**コンパイルは行わないが、現在source/target/cacheの読取り・stat取得を含む**。cargoやbuildを再実行する命令ではない）:

${b('analyze-timings.cjs → inventory.cjs → artifacts.cjs → enrich.cjs → tree-reconcile.cjs → timing-extra.cjs → cache-and-features.cjs → reconcile-details.cjs → final-data.cjs')}。

収集スクリプトは自身の付随出力のみ書くが、元調査後にtarget/working treeが変われば結果も変わる。生成レポート ${b('generate-report.cjs')} は ${b('wx')} で上書きを拒否する。今回の観測値は保存JSON/CSVと入力hashに紐付けて参照すること。**cleanup・削除や再ビルドはこの手順に含まれない**。
`;
fs.writeFileSync(dest,text,{flag:'wx'});console.log(dest,Buffer.byteLength(text),'bytes');
