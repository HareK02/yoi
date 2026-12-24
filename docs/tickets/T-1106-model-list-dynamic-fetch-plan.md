# T-1106 実装方針: Provider のモデル一覧動的取得

対象: `opencode-go`（OpenCode Go）と `codex-oauth`（ChatGPT Codex OAuth）。

## 背景（現行実装）

- 静的カタログ: `resources/providers/builtin.toml` / `resources/models/builtin.toml`。
  ユーザーは `providers.toml` / `models.toml` で全置換（`crates/manifest/src/model_catalog.rs`）。
- Provider 定義 `ProviderEntry { id, display_name, scheme, base_url, auth_hint,
  default_capability, default_context_window }`。取得先フィールドは未実装。
  - `opencode-go`: `openai_responses`, `base_url = https://opencode.ai/inference/go/openai/v1`, `secret_ref`。
  - `codex-oauth`: `openai_responses`, base_url なし（実行時 `https://chatgpt.com/backend-api/codex`）, `codex_oauth`（`~/.codex/auth.json`）。
- 解決: `resolve_model_manifest` が `<provider>/<model_id>` → `ModelConfig`。
  既知 Provider の未知モデルは warning + `provider.default_capability` へフォールバック
  （`model_catalog.rs:298-308`）。`split_ref` はスラッシュ入り id 対応済み。
- Worker: `install_model_configuration` が静的カタログから
  `BTreeMap<reference, ModelManifest>` を組み、`MainModelOwner::descriptor()` が
  `core.model` の `choices` を公開。`check`/`prepare` は map 外の ref を拒否
  （`configuration/model.rs:114-118,319-341`）。
- Console: `WorkerModelPicker.svelte` + `worker-config.ts` が
  `config_list`/`config_get`/`config_set` で `descriptor.choices` を描画・選択。
  再取得トリガーは未実装。
- `yoi setup-model`: `crates/tui/src/setup_model.rs` が静的カタログのみで選択肢を作り
  `ref` の Profile を生成。
- 認証基盤: `worker/src/model_client.rs` の `resolve_auth`
  （secret store / ファイル / `CodexAuthProvider`）。`CodexAuthProvider` は `agen`
  （`codex` feature）にあり Bearer + `ChatGPT-Account-Id` + FedRAMP ヘッダを返し
  トークン自動更新を内包。`agen` は `reqwest` を持つ。

## 方針

### 設定面（`ProviderEntry` 拡張）

```toml
[[provider]]
id = "opencode-go"
# ...既存項目...
model_list = { format = "openai_models", url = "https://opencode.ai/inference/go/openai/v1/models" }

[[provider]]
id = "codex-oauth"
# ...既存項目...
model_list = { format = "signin_with_chatgpt", url = "https://chatgpt.com/backend-api/codex/models?client_version=0.179.0" }
```

- `model_list: Option<ModelListSource>` を追加（未設定なら取得しない＝通信ゼロ）。
- `ModelListSource { url, format }`。`url` は推論先 `base_url` と分離（builtin は同一オリジン）。
- `format` は URL から推測せず明示:
  - `openai_models`: `{"data":[{"id":"vendor/model-a"}]}`。label＝`data[].id`、推論 id も同値。
  - `signin_with_chatgpt`: `{"models":[{"slug","display_name","visibility"}]}`。
    `visibility=="list"` のみ、サーバー順、表示 `display_name`、推論 `slug`。
- Codex の list URL は ChatGPT バックエンドの
  `GET https://chatgpt.com/backend-api/codex/models?client_version=<version>`
  （ChatGPT OAuth 必須。`models[]` の `visibility=="list"`、`slug`/`display_name`）。
  Platform API（`api.openai.com/v1/models`）は ChatGPT OAuth トークンを拒否（403）するため使わない。
  `client_version` は必須（欠落で 400）かつバージョンでカタログがゲートされる
  （古い版は空一覧を返す）ため、builtin は現行版を固定し、空応答時に引き上げる。

### 取得・認証・秘密

取得は実行側（Worker / `setup-model` CLI）。認証は Provider 自身の `auth_hint` を流用し
既存 `resolve_auth` と同じ規則:

- `None` → ヘッダなし
- `SecretRef` / `ApiKey` → `Authorization: Bearer <key>`
- `CodexOAuth` → `CodexAuthProvider::headers()`

秘密保護・転送制限:

- 取得要求のヘッダ値は `set_sensitive(true)`、URL query・ヘッダ・本文をログ/UI に出さない。
- リダイレクトは同一 scheme+host のみ許可。クロスオリジンへ認証ヘッダを再送しない。
- 一覧は Provider id でスコープし、異なる Provider・認証範囲を混ぜない。

### マージ・不変条件

キーは `(provider.id, model_id)`。

1. 静的カタログが常に優先（能力・context 上限・表示名を維持）。
2. 動的エントリは `capability=None`/`context_window=None` で取り込み、
   `provider.default_capability`／`default_context_window` にフォールバック。
   id から能力を推測しない。`signin_with_chatgpt` は `visibility=="list"` のみ採用。
3. 再取得で追加・削除を反映するが、**現在選択中（effective/pending）の ref は落とさない**。
   実行中の `worker.manifest.model`（フル snapshot）には触れない。

### レイヤー別変更

- `agen`: 新規 `providers/model_list.rs`
  （`ModelListFormat` / `ModelListEntry{id,display_name}` / `ModelListAuth` /
  `fetch(url,format,auth)`、タイムアウト＋同一オリジンリダイレクト制御＋2 形式パース）。
- `manifest`: `ProviderEntry.model_list` 追加（`ModelListFormat` は agen から re-export）。
  `ModelEntry.display_name: Option<String>` 追加。`resolve_model_manifest` は変更不要。
- `worker`: `model_client.rs` に `AuthRef`→`ModelListAuth` 変換と `fetch_provider_models`。
  `configuration/model.rs` の `MainModelOwner.models` を共有可変カタログ化し、
  明示リフレッシュで非同期取得してマージ。`descriptor()` に動的 choice＋`{"dynamic":true}` metadata。
  （当初案の「起動時ベストエフォート取得」は、Worker 構築時に実ネットワークと
  Codex トークン更新を伴う副作用を避けるため、明示リフレッシュを主トリガーに変更。
  構築・復元時は通信ゼロで、descriptor の状態は `idle`/`disabled` を表示する。）
- protocol/Console: `ConfigDescriptor.metadata` 追加（`core.model` に
  `disabled/loading/ok/empty/error` を公開）。`Method::ModelListRefresh{request_id}` 追加
  （`config_list` に副作用を持たせない）。`WorkerModelPicker.svelte` に「一覧を更新」アクション、
  動的ラベル・失敗（空 vs エラー）表示。
- `tui`/`setup-model`: `tui` に `agen` codex feature を追加。`load_model_choices()` を非同期化し
  `model_list` 設定 Provider だけ best-effort 取得→静的優先マージ。書く Profile は従来どおり `ref` のみ。

## 受け入れ確認（模擬 endpoint）

- 未設定で通信ゼロ。
- 2 形式の取得→候補追加→選択→正しい Provider・id で request 生成。
- `signin_with_chatgpt` の visibility・display_name・slug。
- 再取得での追加・削除と選択中モデルの不変。
- 静的との重複・スラッシュ入り id・複数 Provider。
- 認証失敗・タイムアウト・不正応答・正常な空一覧の区別、秘密の非漏洩。
- クロスオリジンリダイレクトで認証ヘッダ非転送。

## 実装順

1. `agen` の取得基盤＋単体テスト。
2. `manifest` 設定型＋builtin 2 Provider 設定。
3. Worker 統合。
4. protocol/Console の refresh・状態表示。
5. `setup-model`。
6. 受け入れ試験＋設定例・応答形式・更新方法の文書化。

## 実装結果（確定事項）

- トリガー: モデル選択パネルを開いたときの自動取得と、⟳ アイコンボタンによる明示リロード
  → `Method::ModelListRefresh`。Worker 構築・復元・内部 SubWorker 生成では一切取得しない。
  `yoi setup-model` は実行時にのみ best-effort 取得する。
- 完了通知: 専用イベントは追加せず、`core.model` descriptor の
  `metadata.model_lists`（`<provider>` → `idle|disabled|loading|ok|empty|error`、
  `ok` は `count`、`error` は検証済みメッセージ）を Console がポーリングして判定する。
  リフレッシュ応答時点ですでに `loading` が記録されるため取りこぼしなし。
  Provider 別の状態（`fetched` / `failed` 等）は UI に表示しない。成功は無言で、
  失敗は既存の通知経路（`WorkerModelSettings.notify`）で Provider ごとに通知する。
- マージ: `(provider.id, model_id)` キーで静的優先。動的エントリは Provider 既定能力・
  context window に解決され、選択中（effective/pending）の ref は再取得でも落とさない。
  取得失敗時は既存の動的エントリを保持し、状態だけ `error` にする。
- 更新方法（ユーザー向け）:
  - Console: モデル設定（モデル選択）を開くと自動取得。⟳ ボタンで再取得。
  - CLI: `yoi setup-model` 実行時に一覧取得を試み、失敗しても静的カタログで継続。
  - カスタム Provider には `providers.toml` の `model_list = { format, url }` で宣言する。
    `format` は `openai_models` / `signin_with_chatgpt` のいずれか明示必須。
- 受け入れ確認の対応:
  - 未設定で通信ゼロ: worker `providers_without_model_list_are_never_contacted`、
    tui `dynamic_fetch_skips_unconfigured_and_unauthenticated_providers`。
  - 2 形式・複数 Provider・visibility・display_name/slug・スラッシュ id:
    agen `model_list` テスト群、worker `refresh_merges_two_mock_providers_in_declared_formats`。
  - 静的優先・追加/削除・選択中保護: worker `merge_*` テスト群、tui `dynamic_choices_*`。
  - 認証/タイムアウト/不正応答/空一覧の区別・秘密非漏洩・クロスオリジン非転送:
    agen `model_list` テスト群、worker `fetch_failure_is_error_state_and_retains_dynamic_entries`、
    `model_list_auth_maps_none_missing_and_file_keys`。
  - 選択→request 生成の解決先: worker `merge_adds_dynamic_entries_and_static_catalog_wins`
    （dynamic snapshot の scheme/base_url/auth/model_id/context_window を検証）。
