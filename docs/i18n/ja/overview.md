# 概要

herdr-mcp は**単体で動作する汎用ローカル実行サービス**です。特定のターミナルに依存せず、**Web AI の推論・計画能力**を自分の開発マシンへ接続し、ファイル読み書き・Git 操作・コマンド実行を提供します。必要に応じて複数のモダン端末チャネルも接続できます。

> **バージョン注記:** 現在の Cargo パッケージバージョンは `1.6.0` です。

## 概要：単体コア＋選択可能な端末チャネル

最小構成のシステムモデルは 3 層です：

```text
ChatGPT / Claude / Grok / MCP Client
      │ MCP + OAuth (HTTPS)
      ▼
Cloudflare Edge
      │ authenticated outbound WSS link
      ▼
herdr-mcp（単体ローカルサービス）
      ├─ workspace_roots：ファイル / Git / exec（端末不要）
      ├─ herdr_mcp.terminal.*：組み込み pty（macOS/Linux/Windows）+ 任意の herdr-core (hc) / TUI / Rex / tmux
      └─ 任意のブラウザ拡張：Control Center / Continuity / WebChat 連携
```

従来版と異なり、**herdr-mcp は Herdr TUI に縛られません**：

- **端末なしで即利用可能**：端末ランタイムが未導入の環境では、初回インストール時に自動で `runtime.backend` = `none` を選択します。`config.json` に `workspace_roots` を設定すれば、18 個の公開ツールのうち 15 個がローカルで動作します。
- **端末チャネルはユーザーが選択**：ライブペインや対話シェル、ローカル Agent 委譲が必要な場合は、組み込み `pty`（macOS/Linux/Windows）や Herdr App（`herdr-core` / `hc`）、従来の Herdr TUI、Superlogical Rex、tmux（`3.3`+）を誠実な結果グレード付きで明示指定でき、プロバイダ間の暗黙フォールバックは行いません。日常のローカル端末操作には `herdr-mcp` 同梱の `hm` CLI も利用できます（[CLI リファレンス](cli-reference.md)参照）。
- **受信ポート非公開の複数マシン管理**：各ワークステーションが自分の Cloudflare Worker へ外向き暗号化 WSS Link を張り、不変の `device_id` で明示的にルーティングします。

## リクエストの流れと事実の保管場所

1. **計画と呼び出し**：ChatGPT またはローカル MCP クライアントがツール呼び出し（例：`herdr_inspect`、`herdr_fs_read`、`herdr_exec_start`、`herdr_call`）を発行します。
2. **公開入口とルーティング**：Cloudflare Worker が OAuth を検証し、`device_id` に基づいてオンラインのワークステーション Link へ転送します。
3. **ローカル実行と安全ゲート**：`herdr-mcp` がプロジェクトルート（`workspace_roots` または検証済みワークスペース）、`HERDR_MCP_READONLY`、macOS TCC broker、冪等台帳を検証してから実行します。
4. **端末ルーティング（任意）**：`herdr_mcp.terminal.*` の呼び出しは明示プレフィックス（`core:`、`tui:`、`rex:`、`tmux:`、`pty:`）と世代バインド参照に基づき指定プロバイダへ振り分けられます。

事実データの境界は層ごとに明確に分かれています：

| 層 | 保持する事実 | 備考 |
| --- | --- | --- |
| **リポジトリ** | ファイル・diff・ブランチ・コミット | コードの唯一の信頼できる情報源 |
| **herdr-mcp 状態ディレクトリ** | デバイス ID・`config.json`・exec ログ・冪等台帳・連続性チェーン | `~/.config/herdr-mcp`（および OS 資格情報ストア）に保存 |
| **任意の端末チャネル** | ライブペイン出力・PTY・実行中プロセス | 対応チャネル有効時のみ存在し、チャットセッションから独立 |
| **Cloudflare Edge** | OAuth 認可・デバイス登録表・Link ルーティング | ローカルリポジトリ自体は保存しません |

## 責務分担

- **Web AI（プランナー）**：目的を理解して計画を立て、決定的ファイル／Git／exec ツールを直接実行し、独立した推論が必要なときだけローカル Agent に委譲します。
- **herdr-mcp（ローカルサービス）**：`18` 個の公開 MCP ツールとプロバイダ中立の `herdr_mcp.terminal.*` ルータを提供し、安全ゲート・外向き WSS Link・署名検証付き自己更新を管理します。
- **任意の端末チャネル（作業現場層）**：[端末チャネルと単体動作モード](terminal-channels.md)を参照してください。
- **ブラウザ拡張（任意の戻りループ）**：Chrome Side Panel の Control Center、ID 不要のセッション引き継ぎ、マルチ WebChat 制御を提供します。標準 MCP 自体は拡張なしで利用できます。

設計思想と委譲境界は[アーキテクチャ](architecture.md)、他ツールとの比較は[エコシステム比較](herdr-vs-ecosystem.md)を参照してください。

## どこから始めるか

- **Coding Agent に自動導入させる**：[Agent インストール](agent-install.md)
- **手動インストールと単体設定**：[手動インストール](install.md)
- **導入後の最初の実タスク**：[クイックスタート](quick-start.md)
- **単体モードと 5 端末チャネル**：[端末チャネルと単体動作モード](terminal-channels.md)
- **ChatGPT / 複数マシン接続**：[ChatGPT Connector](chatgpt-connector.md) · [複数マシン群制御](existing-worker-connect.md)
- **ブラウザ拡張を追加する**：[ブラウザ拡張](extension.md)
- **エラー時の切り分け**：[トラブルシューティング](troubleshooting.md)
