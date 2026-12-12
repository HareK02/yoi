# OpenCode Go・Command Code 接続監査（2026-12-12）

公開公式資料と認証なしのモデル一覧GETで接続契約を確認した。認証済み推論は実施しておらず、以下は実サービスの動作保証ではない。契約・課金・アカウント設定・credentialは変更していない。

## 接続と契約

| 項目 | OpenCode Go | Command Code |
| --- | --- | --- |
| Yoi `base_url`（schemeが`/v1/chat/completions`を付加） | `https://opencode.ai/inference/go/openai` | `https://api.commandcode.ai/provider` |
| 認証 | Consoleの対象workspace API keyをBearerで送る | StudioのAPI keyをBearerで送る |
| 確認したモデルID | `deepseek-v4-pro` | `deepseek/deepseek-v4-flash` |
| 確認したcontext上限 | 1000000 | 1000000 |
| APIで使用する枠 | Go / Go Plus / Go Teamsの対象key・memberの枠 | GOAT / Pro / Max / Teamのplan credits。**Go allowanceはAPI対象外でextra usageのみ** |
| 固有のHTTP差分 | 固有User-Agentと会話ごとのstable `x-opencode-session` | 基本Chat Completions契約を再利用 |

OpenCode Goはcoding agent用途を許可する。Go / Go Plusではsubscriberのpersonal keyまたはservice account key、Go Teamsではmember personal keyが対象で、service accountはGo Teamsの枠に含まれない。Yoiは会話のcache keyをsession headerへ投影し、欠落・空・不正値は送信前に失敗させる。会話IDを持たない独立Jobへの利用はこの実装では対応済みとしない。

OpenCodeの通常従量root `/inference` へ切替えず、Go root `/inference/go` を固定する。ただし、**サーバー側のUse balanceが有効ならGo枠超過時にworkspace残高へ課金される**。Go Teamsは初期値がonと公式資料にある。subscriptionのみで使う場合は利用者がConsoleでこの設定を確認する必要がある。Yoiはこの設定を変更・検証できず、課金制御を保証しない。

Command Codeの同じAPIは従量creditでも使える。GoプランをAPI対応プランと誤認しないこと。利用者の契約・モデル別枠・extra usage/auto top-up設定は未確認で、Yoiは購入・upgrade・credit追加を行わず、失敗時に別providerや通常従量APIへfallbackしない。古いProvider紹介ページの料金説明には現行docsとの相違があるため、現在のplan条件は現行provider docsとpricingを根拠にした。

## 既存経路への最小設定例

既存secret storeに、それぞれ `providers/opencode-go/default`、`providers/command-code/default` の論理IDで対象API keyが登録されている場合のModelManifest契約例（Profileの`model`部分）。秘密値はmanifestへ書かない。

```toml
[model]
ref = "opencode-go/deepseek-v4-pro"
```

```toml
[model]
ref = "command-code/deepseek/deepseek-v4-flash"
```

独自のsecret論理IDを使う場合は既存のauth overrideを明示する。

```toml
[model]
ref = "command-code/deepseek/deepseek-v4-flash"
auth = { kind = "secret_ref", ref = "my-subscription-key" }
```

catalogのuser overrideはbuiltinとmergeせず置換する既存契約なので、独自catalog利用者にはこの追加が自動で現れるとは限らない。実ユーザー設定や保存済みSessionは書換えない。

## 能力と互換性の境界

代表モデルはtextとsequential function toolsのみをadvertiseする。vision、structured output、parallel tools、reasoning effort/budget制御は確認済み機能として表示しない。未知モデルのprovider defaultも最小能力とし、他modelの能力を外挿しない。OpenCode公開metadataの`reasoning_field: reasoning_content`に合わせ、そのdeltaとassistant tool往復のreasoning textを既存Reasoning Itemで保持する局所オプションを使う。Command Codeでも存在する場合だけ同じfieldを保持し、欠落を補造しない。generic OpenAI Chatの既定wire shapeは変えない。

streamingとtool resultは既存Chat CompletionsのSSE・function/tool message契約を再利用する。認証、model/endpoint不正、利用不可、rate limit、service errorは既存transportのHTTP status/bodyを保持する単一試行で返す。fixtureは合成した契約データであり、実サービスで採取した通信とは称さない。

## 根拠（すべて2026-12-12 UTC確認）

- [OpenCode Go](https://opencode.ai/docs/console/go/)：対象key、他agent利用、session/UA、枠とUse balance。
- [OpenCode Harnesses](https://opencode.ai/docs/console/harnesses/)：Goと従量の別root、API path、Bearer認証。
- [OpenCode Model list API](https://opencode.ai/docs/console/api/models/) と [公開Go models](https://opencode.ai/inference/go/v1/models)：ID、context、tools、reasoning field。公開GET200。
- [OpenCode Inference API](https://opencode.ai/docs/console/api/inference/)：stream末尾usage、cost/billing source。
- [Command Code Provider docs](https://commandcode.ai/docs/provider)：endpoint、Bearer、plan creditsとGo extra usage、stream/tool/error契約。HTML本文抽出失敗時は同じ公開URLをDeno fetchしscript/style除去して確認。
- [Command Code公開models](https://api.commandcode.ai/provider/v1/models)：ID、context、supported endpoints。公開GET200。
- [Command Code Pricing](https://commandcode.ai/pricing)：API対応プランとGoの制限。
- [Command Code Provider紹介](https://commandcode.ai/provider) と [2026-05-21記事](https://commandcode.ai/blog/command-code-provider-api)：旧説明との相違確認。現行plan条件の正本にはしない。
- [Command Codeのharness記事](https://commandcode.ai/blog/how-did-we-make-kimi-k2.6-beat-opus-4.7)：reasoningの有無・upstream変換の差を説明。個々のAPI応答でfieldが必ず返るという保証には使わない。
