# アーキテクチャと設計原則

*Web モデルが単体ローカルサービスを安全に操作し、必要に応じてモダンな端末チャネルへ接続する構成。*

herdr-mcp の目的は「ローカルのシェルをそのままインターネットに公開すること」ではありません。**計画、決定的なローカル実行、任意の端末チャネル、公開ルーティング**を明確な責務境界に分離しています：

- **Web AI（プランナー）**：会話全体の文脈を保持し、目的や手順を決定します。決定的ツールを直接呼び出し、独立した推論が必要なときだけローカル Agent に委譲します；
- **Cloudflare Edge（公開エントリ）**：安定した HTTPS OAuth / MCP エンドポイントと明示的な `device_id` ルーティングを提供し、受信ポートを開放しません；
- **herdr-mcp（単体ローカルサービス）**：`runtime.backend`（`none` | `herdr-core` | `tui`）で動作し、`none` モードでは `workspace_roots` 上のファイル・Git・ネイティブ実行を提供しつつ、`herdr_mcp.terminal.*` で選択可能な端末チャネルを統合します；
- **ブラウザ拡張（任意の戻りループ）**：Chrome Side Panel の Control Center、ID 不要のセッション引き継ぎ、マルチ WebChat 制御を提供します。標準 MCP は拡張なしで動作します。

```text
ChatGPT / Claude / Grok / MCP Client
      │ MCP + OAuth (HTTPS)
      ▼
Cloudflare Edge (OAuth · device_id routing)
      │ authenticated outbound WSS link
      ▼
herdr-mcp ローカルサービス (18 公開ツール · 安全ゲート · 冪等台帳)
      ├── workspace_roots: ファイル / Git / exec (none モードで完結)
      ├── herdr_mcp.terminal.*: 組み込み pty: (macOS/Linux/Windows) + 任意の core: / tui: / rex: / tmux:
      └── Native Messaging (0600 socket) ──► 任意のブラウザ拡張
```

## 設計原則

1. **計画は Web AI に残す**：最も広い文脈を持つプランナーが、次に何を確認し、何を直接実行し、いつ委譲するかを判断します。
2. **決定的操作は直接実行する**：ファイル読み取り、`git status`、小さなパッチ、単体テストは別の Coding Agent を起こさず直接ツールで実行します。
3. **単体コアと選択可能な端末チャネル**：端末ランタイム未導入でも動作し、チャネル有効時は明示プレフィックスでルーティングして暗黙フォールバックを行いません。
4. **真実はチャットではなくローカル状態にある**：コードと diff は Git リポジトリに、exec ログとタスク台帳は `~/.config/herdr-mcp` に、ライブペインは選択した端末チャネルに属します。
5. **失敗時は再試行前に事実を確認する**：タイムアウトは未実行を意味しません。実状態を再読み取りしてから同じ冪等キーで扱うか判断します。
6. **明確な境界による安全性**：`workspace_roots` / managed root がファイル範囲を制限し、Native Messaging と公開 OAuth を分離し、不確実な書き込みを盲目的に再生しません。

## なぜ受信ポートではなく外向き Edge なのか

ローカルの MCP HTTP ポートを直接公開すると、TLS、固定アドレス、NAT 越え、認証運用を各マシンが抱えることになります。herdr-mcp はワークステーション側から自分の Cloudflare Worker へ**外向き暗号化 WSS Link**を張ります：

- ネットワークや IP が変わっても Connector URL と OAuth `iss` / `aud` は安定します；
- 公開クライアントは Edge OAuth を使い、ローカルの loopback bearer に触れません；
- ワークステーションは受信ポートを一切開きません；
- 1 つの Edge Worker から不変の `device_id` で複数マシンを明示ルーティングできます；
- ローカル runtime を更新しても公開 Connector URL は変わりません。

## 18 個の公開ツールと `herdr_call` 統一拡張面

ワークステーションの Runtime Execution Contract は **epoch 7 / 18 tools**、ファーストパーティ DEV/PROD 公開 Edge contract は **epoch 8 / 19 actions**（Edge ローカルの `herdr_devices` を含む）です。凍結された epoch `6` / `5` / `4` / `2` は有界な互換・ロールバック基準として維持され、epoch `3` は履歴および非 DEV/PROD ベースラインです。

| カテゴリ | 公開ツール | 単体 `none` モード |
| --- | --- | --- |
| 観測・発見 | `herdr_inspect`、`herdr_methods`、`herdr_call` | すべて利用可能（`herdr_call` は macOS/Linux/Windows 組み込み `pty` と登録済み `tmux`/`rex` を含む） |
| ファイル・検索 | `herdr_fs_read`、`herdr_fs_list`、`herdr_fs_grep`、`herdr_fs_image`、`herdr_fs_write`、`herdr_fs_edit`、`herdr_fs_patch` | 検証済み `workspace_roots` 上ですべて利用可能 |
| Git・実行 | `herdr_git`、`herdr_exec`、`herdr_exec_start`、`herdr_exec_read`、`herdr_exec_kill` | 検証済み `workspace_roots` とネイティブ `ExecRegistry` 上で利用可能 |
| 従来型端末 Agent ライフサイクル | `herdr_prompt`、`herdr_since`、`herdr_skill` | `terminal_runtime_not_configured` を返す（`tui` または `herdr-core` が必要） |

ロングテール機能とマルチ端末チャネルは `herdr_methods` + `herdr_call` の配下にまとめ、モデルのツール定義を肥大化させません：

- **`herdr_mcp.terminal.*`**：`core:`・`tui:`・`rex:`・`tmux:`・`pty:` を束ねるプロバイダ中立ルータ（[端末チャネルと単体動作モード](terminal-channels.md)を参照）；
- **`herdr_mcp.skill.*`**：必要時に読み込むモジュール式運用指針（workstation control、file search/mutation、Git、exec、agent dispatch、orchestration、self-verification）。

## 直接実行とローカル Agent 委譲の境界

委譲可能なランタイム（`tui` または `herdr-core`）が有効な場合も、日常作業は直接実行し、並列調査や深い調査だけローカル Agent に任せます：

- **直接実行**：単一ファイル読み取り、明確な小規模パッチ、`git diff`、対象テスト実行；
- **ローカル Agent 委譲**：複数ファイルにまたがる原因調査、モジュール単位の並列作業、長時間の反復修正；
- **並列編集の分離**：同時にコードを変更する worker ごとに独立した Git worktree または別ディレクトリを使用；
- **実状態で検収**：Agent の文章ではなく `herdr_git` とテスト出力を真実とし、タイムアウト時も実状態確認なしに再送しません。

## ファイルシステムと macOS TCC の安全境界

リモートツールが `$HOME` 全体を自由に閲覧することはありません：

- **単体 `none` モード**：`config.json` で検証済みの `workspace_roots`（絶対パス、`..` なし、実在正規ディレクトリ、`HOME` ルート／上位・機密パス・macOS TCC 保護フォルダを除外）に限定。Git リポジトリは読み書きと `herdr_git` が有効、非 Git ディレクトリは読み取り／実行のみです；
- **Git-backed managed root**：`HERDR_MCP_READONLY`、`HERDR_MCP_WRITE_ROOTS`、dirty confirmation、busy confirmation の多段ゲートを適用します；
- **non-Git operational root**：`$HOME` 外の厳密一致ディレクトリでは読み取りと実行（`herdr_fs_read/list/grep/image`、`herdr_exec*`）を許可し、ファイル書き込みは `operational_root_mutation_unsupported` で fail-closed します；
- **macOS TCC broker**：保護フォルダのファイル／Git 操作は固定署名された `~/.config/herdr-mcp/tcc-broker/herdr-mcp-broker` の許可リスト経由で実行されます。`herdr_exec` はワークステーションユーザー権限で動作し、**サンドボックスではありません**。

## 非同期タスク・冪等性・段階的縮退

長時間タスクは 1 回の HTTP リクエストをブロックせず、永続 `operations` 台帳による非同期ライフサイクルを使います：

- `herdr_prompt` / `herdr_mcp.agent.task.dispatch` は `idempotency_key` に対応し、即座に安定した `task_id` と Runtime `turn_id` を返します；
- 書き込み時は構造化された失敗フェーズと誠実な `delivery_state` グレード（`delivered` / `accepted` / `not_delivered` / `unknown`）を返し、盲目的な再実行を防ぎます；
- 読み取り経路は障害時に狭い list API や直接 Git・ファイル読み取りへ縮退でき、**読み取りは継続性を優先し、書き込みは二重実行を絶対に防ぎます**。

## ブラウザ安全境界と Runtime A/B

- **ブラウザとローカル IPC**：Chrome 拡張は Native Messaging でローカル host に接続し、現在ユーザー専用の mode-`0600` Unix ソケット（`~/.config/herdr-mcp/extension.sock`）経由で通信します。Web ページスクリプトがローカル bearer を保持することはありません；
- **Runtime A/B と Edge の分離**：公開 Edge アドレスを変えずに、ローカルバイナリは不変 generation と `runtime/current` の切替、Sigstore 証明検証、schema 互換ロールバックで更新できます（[Runtime 自己更新](runtime-self-upgrade.md)を参照）。

## 関連ドキュメント

- [端末チャネルと単体動作モード](terminal-channels.md)
- [クイックスタート](quick-start.md)
- [ChatGPT Connector](chatgpt-connector.md)
- [ブラウザ連続作業](browser-continuity.md)
- [プラットフォームサポートマトリクス](platform-support-matrix.md)
- [エコシステム比較](herdr-vs-ecosystem.md)
- [トラブルシューティング](troubleshooting.md)
