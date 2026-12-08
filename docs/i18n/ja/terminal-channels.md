# 端末チャネルと単体動作モード

*herdr-mcp 1.5 は特定のターミナルに依存しません。単体で導入・実行でき、必要に応じて Herdr App（`herdr-core`）、Herdr TUI、Rex、tmux を接続できます。*

> **バージョン注記:** 現在の Cargo パッケージバージョンは `1.4.1` であり、`1.5` は `main` ブランチで予定されている次期リリースです。本ページに記載の技術仕様はすべて現在の `main` ソースコードで確認済みです。

## 単体汎用サービス：`runtime.backend` と `workspace_roots`

`herdr-mcp` は端末ランタイムを一切インストールしなくても単体で導入・動作します。`~/.config/herdr-mcp/config.json` の `runtime.backend` は 3 つの明示値を取り、暗黙フォールバックは行いません：

| `runtime.backend` の値 | 役割 | 利用シーン |
| --- | --- | --- |
| `none` | **単体動作モード** | 端末ランタイム未導入、または登録済み `tmux` / `rex` の読み取り専用エンドポイントのみ使用 |
| `herdr-core` | **Herdr App（`hc`）モード** | `herdr-core` ソケットを主バックエンドとして使用 |
| `tui` | **Herdr TUI モード** | 従来の `herdr` CLI と `herdr server` の永続ワークスペースを使用 |

新規インストール時の既定設定は、`PATH` 上でローカル `herdr` 実行ファイルが見つかった場合のみ `tui` を選択し、見つからなければ `none` を記録します。

`none` モードでは、`config.json` の `workspace_roots` にアクセスを許可するプロジェクトルートを指定します：

```json
{
  "runtime": {
    "port": 8772,
    "backend": "none"
  },
  "workspace_roots": [
    "/path/to/your-project"
  ]
}
```

境界検証ルール：

- `workspace_roots` には空でない絶対パス、`..` を含まない既存の実在正規ディレクトリのみ指定可能；
- `HOME` ルートやその上位ディレクトリ、機密ディレクトリ、macOS TCC 保護フォルダ（`Documents`、`Desktop`、`Downloads`）は拒否されます；
- **18 個の公開ツールのうち 15 個が端末なしでローカル動作**：`herdr_methods`、`herdr_inspect`、`herdr_call`、`herdr_fs_read`、`herdr_fs_list`、`herdr_fs_grep`、`herdr_fs_image`、`herdr_fs_write`、`herdr_fs_edit`、`herdr_fs_patch`、`herdr_git`、`herdr_exec`、`herdr_exec_start`、`herdr_exec_read`、`herdr_exec_kill`；
- 従来型ペイン／Agent ライフサイクル向けの 3 ツール（`herdr_prompt`、`herdr_since`、`herdr_skill`）のみ `terminal_runtime_not_configured` を返します；
- `none` モードでも、`terminals.tmux` または `terminals.rex` にローカルエンドポイントが登録されていれば、`herdr_call` 経由の読み取り専用 `herdr_mcp.terminal.list`、`herdr_mcp.terminal.get`、`herdr_mcp.terminal.read`、`herdr_mcp.terminal.search` は利用できます。

## プロバイダ中立エントリ：`herdr_mcp.terminal.*`

すべての端末チャネルは `herdr_mcp.terminal.*` 名前空間の単一ルータと明示的なターゲットプレフィックスを共有します：

- **読み取り専用動詞**：`herdr_mcp.terminal.list`、`herdr_mcp.terminal.get`、`herdr_mcp.terminal.read`、`herdr_mcp.terminal.search`（集約ファンアウトは `15` 秒の共通デッドラインを持ち、単一エンドポイント障害時は部分結果を返し、単一ターゲット呼び出しは fail-closed で失敗します。`terminal.get` は本文を読まず単一ターゲットのメタデータと世代のみを返します）；
- **受領証ゲート付き書き込み動詞**：`herdr_mcp.terminal.run`、`herdr_mcp.terminal.send`、`herdr_mcp.terminal.keys`、`herdr_mcp.terminal.kill`；
- **明示的ターゲットプレフィックス**：`core:<address>`、`tui:<w:p>`、`rex:<session>/<block>`、`tmux:%<pane>` または `tmux:<session>:<window>.<pane>`；
- **世代バインド参照**：`core_ref_v1|*`、`tui_ref_v1|*`、`rex_ref_v1|*`、`tmux_ref_v1|*` により書き込み前にエンドポイントと世代を検証し、再起動や置換後の誤爆を防止します；
- **暗黙フォールバックなし**：エラー応答は常に `fallback_allowed: false` を返し、別プロバイダへ自動切替しません；
- **単一マシンスコープ**：`herdr_mcp.terminal.*` への非空 `machine` パラメータは `cross_machine_unsupported` で拒否されます。複数マシンのルーティングは Cloudflare Edge 層の `device_id` が担います（[複数マシン群制御](existing-worker-connect.md)を参照）。

## 4 端末チャネルの機能マトリクス

利用可能な動詞は各プロバイダのプロトコルと受領証証明に基づきます。確証のない書き込み動詞は `write_refused` で拒否されます：

| 端末チャネル | ターゲット形式 / 登録 | `list` / `get` / `read` / `search` | `run` | `send` | `keys` | `kill` |
| --- | --- | --- | --- | --- | --- | --- |
| **Herdr App / `herdr-core` (`hc`)** | `core:<address>`（組み込み Core ソケット自動検出） | 対応 | 対応（明示的 `argv` と `cwd`、作成受領証を記録） | 対応（本ランタイムが `terminal.run` で作成し作成受領証を持つ端末限定、なければ `creation_receipt_missing`；`if` 条件必須） | 対応（作成受領証付き端末限定；送信キーは `allow_submit: true`、割り込みキーは `allow_interrupt: true` 必須） | 対応（作成受領証付き端末限定；ローカルループバック限定、`client_request_id` 必須） |
| **Herdr TUI** | `tui:<w:p>`（組み込み `herdr.sock`） | 対応 | `write_refused` | `write_refused` | `write_refused` | `write_refused` |
| **Superlogical Rex** | `rex:<session>/<block>`（`terminals.rex` に登録） | 対応 | 対応（shell flavor で起動し作成受領証を記録） | 対応（本ランタイムが `terminal.run` で作成し作成受領証を持つブロック限定、なければ `creation_receipt_missing`；`if` 原語なし、明示的 `backend_instance` 必須） | `write_refused` | `write_refused` |
| **tmux（`3.3` 以上）** | `tmux:%<pane>`（`terminals.tmux` に登録） | 対応 | 対応（作成受領証付きの管理作成、`-N -S <socket>`） | 対応（本ランタイムが `terminal.run` で作成し作成受領証を持つペイン限定、なければ `creation_receipt_missing`） | 対応（本ランタイムが `terminal.run` で作成し作成受領証を持つペイン限定；送信キーは `allow_submit: true`、割り込みキーは `allow_interrupt: true` 必須） | 対応（本ランタイムが `terminal.run` で作成し作成受領証を持つペイン限定、なければ `creation_receipt_missing`） |

補足：

- **従来の Herdr TUI ワークフロー**：`runtime.backend` が `tui` の場合、`herdr_prompt`・`herdr_since`・`herdr_skill` は引き続き従来の TUI ワークスペース／ペインモデルで動作します。一方、新しい `herdr_mcp.terminal.*` ルータ内では TUI は読み取り専用動詞のみ提供します。
- **Superlogical Rex プロトコルと受領証境界**：登録された Unix ソケット上の `/api/control` へ `rex.control.v1` WebSocket で接続します（対応 API リビジョン `12`〜`24`）。`terminal.send` は tmux と対称の作成受領証ゲートを適用し、本ランタイムが `terminal.run` で作成して永続受領証を持つブロックのみ書き込みを許可します。既存ユーザーブロックやラベルのみのブロックは接続前に `creation_receipt_missing` で fail-closed 拒否されます（ラベルは書き込みを認可しません）。また Rex には条件付き `if` 送信原語がないため、`terminal.send` では明示的な `backend_instance` が必須です。
- **tmux 安全境界**：登録済みローカルソケットのみに接続し、`-N -S <socket>` により未起動サーバーの自動起動を防ぎます。アクセス前に 4 層の `after-*` hook 検査を行い、禁止 hook を検出すると `tmux_hooks_present` で fail-closed します。

## 外部端末の登録とリモートアドミッション

`tmux` と `Rex` のソケットは全機自動スキャンされません。`~/.config/herdr-mcp/config.json` に明示登録してください：

```json
{
  "runtime": {
    "port": 8772,
    "backend": "herdr-core"
  },
  "terminals": {
    "tmux": {
      "work": "/tmp/tmux-1000/default"
    },
    "rex": {
      "main": "/path/to/rex/server.sock"
    },
    "remote_read_allowlist": {
      "work": {
        "objects": ["*"]
      }
    }
  }
}
```

リモートおよび Edge 呼び出しのアドミッション規則：

- **ローカルループバック呼び出し**：対応するすべての `herdr_mcp.terminal.*` 動詞が許可されます；
- **非ループバック / Edge 経由の読み取り呼び出し**（`terminal.list`・`terminal.get`・`terminal.read`・`terminal.search`）：`terminals.remote_read_allowlist` への明示一致が必要です（既定は空で `local_loopback_required` により fail-closed）；
- **Edge 経由の書き込み呼び出し**：受領証ゲート付きの `terminal.run`・`terminal.send`・`terminal.keys` のみ許可され、`terminal.kill` は常にローカルループバック限定です（`local_loopback_required`）；
- **明示的 Core 観測読み取り**：`herdr_mcp.core.status`、`herdr_mcp.core.terminals.list`、`herdr_mcp.core.terminals.get`、`herdr_mcp.core.terminals.read` は `remote_read_allowlist` なしで Edge 呼び出しから観測可能です；
- **`none` モードと書き込み動詞**：`runtime.backend` が `none` のとき、`terminal.run`・`terminal.send`・`terminal.keys`・`terminal.kill` は `terminal_runtime_not_configured` を返し、登録済み `tmux` / `rex` への読み取りクエリのみ利用できます。

## 次のステップ

- 単体設定とバックエンド切替：[手動インストール](install.md)
- 全設定キーとコマンド仕様：[CLI リファレンス](cli-reference.md)
- プロトコルと OS サポート境界：[プラットフォームサポートマトリクス](platform-support-matrix.md)
- `terminal_runtime_not_configured` や `write_refused` の切り分け：[トラブルシューティング](troubleshooting.md)
