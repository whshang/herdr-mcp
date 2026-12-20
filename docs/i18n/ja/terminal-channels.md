# 端末チャネルと単体動作モード

*herdr-mcp 1.6.0 は特定のターミナルに依存しない汎用サービスです。単体で導入・実行でき、組み込み `pty`・Herdr App（`herdr-core`）・Herdr TUI・Rex・tmux を誠実な結果グレード付きで統合します。*

> **バージョン注記:** Cargo パッケージバージョンは `1.6.0` です。本ページに記載の技術仕様はすべて現在の `main` ソースコードで確認済みです（`crates/herdr-mcp/src/terminal_router.rs` の `TERMINAL_VERB_DESCRIPTORS`、`crates/herdr-mcp/src/pty_terminal.rs`、`crates/herdr-mcp/src/config.rs`、`crates/herdr-mcp/src/runtime_adapter.rs`）。

## 単体汎用サービス：`runtime.backend` と `workspace_roots`

`herdr-mcp` は外部ターミナルソフトを一切インストールしなくても単体で導入・動作します。`~/.config/herdr-mcp/config.json` の `runtime.backend` は 3 つの明示値を取り、暗黙フォールバックは行いません：

| `runtime.backend` の値 | 役割 | 利用シーン |
| --- | --- | --- |
| `none` | **単体動作モード（従来型主端末なし）** | `tui` や `herdr-core` を主バックエンドとせず、`workspace_roots`・ローカル組み込み `pty`（macOS/Linux/Windows）・明示登録済み `tmux` / `rex` を利用 |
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

`none` モードで動作する範囲：

- `workspace_roots` には空でない絶対パス、`..` を含まない既存の実在正規ディレクトリのみ指定可能（`HOME` ルートやその上位ディレクトリ、機密ディレクトリ、macOS TCC 保護フォルダ `Documents`、`Desktop`、`Downloads` は拒否されます）；
- **18 個の公開ツールのうち 15 個が端末なしでローカル動作**：`herdr_methods`、`herdr_inspect`、`herdr_call`、`herdr_fs_read`、`herdr_fs_list`、`herdr_fs_grep`、`herdr_fs_image`、`herdr_fs_write`、`herdr_fs_edit`、`herdr_fs_patch`、`herdr_git`、`herdr_exec`、`herdr_exec_start`、`herdr_exec_read`、`herdr_exec_kill`；
- 従来型ペイン／Agent ライフサイクル向けの `3` ツール（`herdr_prompt`、`herdr_since`、`herdr_skill`）のみ `terminal_runtime_not_configured` を返します；
- **組み込み `pty`（macOS/Linux/Windows）**：`none` モード下でもローカル動作し、セレクタなしのローカル `herdr_mcp.terminal.list` に含まれます（その他の非対応プラットフォームは `pty_unsupported_platform` を返します）；
- **登録済み `tmux` / `rex` エンドポイント（`RexNone`）**：`none` モードでも、`terminals.rex` または `terminals.tmux` に明示登録されたエンドポイントは、下記マトリクスで各プロバイダに定義された読み取りおよび書き込み動詞を利用できます。`tmux` の書き込みには `terminals.tmux_write_opt_in` が別途必要です。セレクタなしの `terminal.list` / `terminal.search` は登録済み `tmux`/`rex`（`list` は macOS/Linux/Windows の `pty` も含む）のみにファンアウトし、組み込み Core/TUI は無効のままです。

**厳格化注記（`none_terminal_endpoint_admission`）**：`none` は「従来型主端末なし」を意味し、Core や TUI への暗黙経路にはなりません：

- 予約済み組み込みセレクタ（`backend_instance` が `core` または `tui`、`target` が `core:` / `tui:` で始まる、`terminal_ref` が `core_ref_v1|` / `tui_ref_v1|` で始まる呼び出し）は、たとえ外部エイリアスが `core` や `tui` と衝突していても `none` 下では常に `terminal_runtime_not_configured` で拒否されます；
- セレクタなしの `read`・`get`・`run`・`send`・`keys`・`kill`、未登録エイリアス、または登録済みエンドポイントが空の呼び出しも `terminal_runtime_not_configured` を返します（未選択の書き込みは設定読込前に拒否されます）；
- `herdr_methods` も同じ判定関数を共有し、公開カタログと実際のルーティングが一致します。

## プロバイダ中立エントリ：`herdr_mcp.terminal.*`

5 つの端末プロバイダは `herdr_mcp.terminal.*` 名前空間の単一ルータを共有します（ローカルの日常操作は `hm` CLI の `hm ls` / `hm read` / `hm run` / `hm send` / `hm keys` / `hm attach` / `hm wait` でも利用できます）：

- **読み取り動詞**：`list`、`get`、`read`、`search`、`wait`、`events`（集約ファンアウトは `15` 秒の共通デッドラインを持ち、単一エンドポイント障害時は部分結果を返し、単一ターゲット呼び出しは fail-closed で失敗します。`terminal.get` は本文を読まずメタデータと世代のみを返します）；
- **書き込み動詞**：`run`、`send`、`keys`、`kill`、`label`（`herdr-core`、`tmux`、`rex`、`pty` が対応）、`rm`（`herdr-core` と `pty`）、`put`、`exec`（5 プロバイダ共通）、および `dispatch_agent`（`tui` のみ）。`put`、`exec`、`dispatch_agent` でターゲットセレクタ（`target`、`terminal_ref`、`backend_instance`、`expected_generation`）を指定する場合は、`herdr_call` のトップレベル引数として安定した `client_request_id`（`method` や `params` と同階層、`params` 内にネストしない）が必須であり、未指定時は `invalid_params` / `not_delivered` で fail-closed 拒否されます；
- **明示的ターゲットプレフィックス**：`core:<address>`、`tui:<w:p>`、`tmux:%<pane>`（または `tmux:<session>:<window>.<pane>`）、`rex:<session>/<block>`、`pty:<id>`；
- **世代バインド参照**：`core_ref_v1|*`、`tui_ref_v1|*`、`tmux_ref_v1|*`、`rex_ref_v1|*`、`pty_ref_v1|*` により、書き込み前にエンドポイントと世代を検証して再起動や置換後の誤爆を防止します；
- **誠実な結果グレード**：ルータ決済（`settle_write_outcome`）は `delivered`（`ok: true`、実行/受領証を確認済み）、`accepted`（`ok: false`、`code: "delivery_accepted"`、`delivery_state: "accepted"`、`retryable: false`、`fallback_allowed: false`—RPC 受理のみで完了保証なし）、`unknown` / `not_delivered`（`ok: false`、自動再試行なし）を区別します。`accepted` または `unknown` を受け取った場合は再送信せず live 状態を再確認してください；
- **暗黙フォールバックなし・単一マシンスコープ**：エラー応答は常に `fallback_allowed: false` を返し、非空 `machine` パラメータは `cross_machine_unsupported` で拒否されます。複数マシンルーティングは Cloudflare Edge 層の `device_id` が担います（[複数マシン群制御](existing-worker-connect.md)を参照）。

## プロバイダ × 動詞 機能マトリクス

以下の表は `crates/herdr-mcp/src/terminal_router.rs` の `TERMINAL_VERB_DESCRIPTORS`（`terminal.list`・`herdr_methods`・`herdr_inspect` で共有）に対応します：

| 動詞 | `herdr-core` (`core:`) | `tui` (`tui:`) | `tmux` (`tmux:`) | `rex` (`rex:`) | `pty` (`pty:`) |
| --- | --- | --- | --- | --- | --- |
| `list` | `read` | `read` | `read` | `read` | `read` |
| `read` | `read` | `read` | `read` | `read` | `read` |
| `search` | `read` | `read` | `read` | `read` | `read` |
| `run` | `write: delivered` | `write: accepted` | `write: delivered` | `write: delivered` | `write: delivered` |
| `send` | `write: delivered` | `write: accepted` | `write: delivered` | `write: delivered` | `write: delivered` |
| `keys` | `write: delivered` | `write: accepted` | `write: delivered` | `write: accepted` | `write: delivered` |
| `kill` | `write: delivered` | `write: accepted` | `write: delivered` | `write: accepted` | `write: delivered` |
| `wait` | `read` | `read` | `read` | `read` | `read` |
| `events` | `read` | `read` | `read` | `read` | `read` |
| `label` | `write: delivered` | `unsupported` | `write: delivered` | `write: delivered` | `write: delivered` |
| `rm` | `write: delivered` | `unsupported` | `unsupported` | `unsupported` | `write: delivered` |
| `get` | `read` | `read` | `read` | `read` | `read` |
| `put` | `write: delivered` | `write: delivered` | `write: delivered` | `write: delivered` | `write: delivered` |
| `exec` | `write: accepted` | `write: accepted` | `write: accepted` | `write: accepted` | `write: accepted` |
| `dispatch_agent` | `unsupported` | `write: delivered` | `unsupported` | `unsupported` | `unsupported` |
| `view.format` | `unsupported` | `unsupported` | `unsupported` | `read` | `unsupported` |
| `view.blob_read` | `unsupported` | `unsupported` | `unsupported` | `read` | `unsupported` |

`terminal.list`・`herdr_methods`・`herdr_inspect` の `delivery_state_max` は書き込み動詞のプロトコル上限を示し、現在のエンドポイント利用可否ではありません。現在の利用可否は `capabilities` を確認してください（例：未オプトインの `tmux` 書き込み動詞は `unavailable` を返します）。

### プロバイダ別の詳細と安全境界

- **組み込み PTY（`pty`、macOS / Linux Unix PTY & Windows ConPTY）**：
  - macOS・Linux・Windows で利用可能（`pty_terminal::SUPPORTED`）。**その他の非対応プラットフォームは `pty_unsupported_platform` で fail-closed 拒否**されます。ローカルループバック専用です（リモート/Edge 呼び出しは `local_loopback_required`）。（`put`/`exec` は Unix 限定で非 Unix では `put_unsupported_platform`/`exec_unsupported_platform` を返します。）
  - 境界付きインプロセスホスト：最大 `32` 端末、各端末 `2000` 行 / `256 KiB` 履歴バッファ。ホスト終了時に子プロセスを停止し、再起動ごとに `ptygen_*` をローテーションするため旧 `pty_ref_v1|*` は `stale_target` で失敗します。
  - `run` は `backend_instance: "pty"`、`argv`（`1`〜`64` 個の NUL なし文字列、合計 `32 KiB` 以下、`managed_shell: true` 時は省略）、認可済み `cwd` が必須で `pty_creation_receipt` を永続化します。書き込み（`send`・`keys`・`kill`、`label`、`rm`、`put`、`exec`、`dispatch_agent`）は世代バインド `terminal_ref` が必須で、`keys` では `Enter` に `allow_submit: true`（`submit_key_authorization_required`）、`C-c` / `Ctrl+C` に `allow_interrupt: true`（`interrupt_key_authorization_required`）が必要です。`put` は受領証固有インボックスへ `O_NOFOLLOW` で原子配信し、`exec` は検証済み `managed_shell=true` シェル内でのみ境界付き `argv` を実行（`shell_busy`/`shell_state_unknown` で事前拒否）、`dispatch_agent` は非対応です（`agent_identity_unverifiable`）：PTY 子プロセスは呼び出し側が制御する任意コードであり、宣言されたサポート対象エージェントであることを証明する OS の事実が存在しません。
  - `wait`：`text`（NUL なし `1`〜`512` バイト）および/または `state: "exited"` を `timeout_ms`（`0`〜`15000`、既定 `1000`）で待機します。同時 1 件の直列実行・キャンセル対応（`request_cancelled`）・`wait.outcome`（`matched` / `state_reached` / `exited` / `checkpoint`）返却・切り詰め時の `observation_gap: true` 通知を行い、切り詰め履歴で偽陽性 `matched` を返しません。
  - `events`：共有 `toc1.<base64url>` カーソル（`schema_version: 1`、最大 `2048` バイト、`limit` `1`〜`100`、既定 `50`）で `baseline`・`state_changed`・`output_changed`・`label_changed`・`removed`・`observation_gap` を返します。他プロバイダカーソルは `invalid_cursor`、世代不一致は `stale_cursor` を返します。
  - `label`：作成受領証ゲート（`creation_receipt_missing`）付きで永続ラベル（`null` または `1`〜`128` バイトの非制御文字）を設定・消去し、`list`・`get`・`wait`・`events` に投影します。
  - `rm`：**終了済み** PTY のみ対象に作成受領証を確認しリーダードレイン（`2` 秒上限）後にエントリと履歴を削除します。実行中は `terminal_not_finished` で拒否し、暗黙 kill は行いません。
- **tmux（`3.3` 以上、書き込みは既定で無効）**：
  - 1.5 では書き込み（`run`・`send`・`keys`・`kill`）が**既定でオフ**です。明示的オプトインがない場合、`target`・`backend_instance`・`terminal_ref` のいずれを使っても `write_opt_in_required` で拒否され、機能要約では `unavailable`（`write_opt_in: false`）と報告されます。
  - 書き込むエイリアスのみ `config.json` の `terminals.tmux_write_opt_in` に明記してください（下の設定例および[ランタイム自己更新](runtime-self-upgrade.md)のアップグレード注記を参照）。
  - `-N -S <socket>`、4 層 `after-*` hook 検査（`tmux_hooks_present`）、`send`/`keys`/`kill` の作成受領証ゲート（`creation_receipt_missing`）、`keys` の `allow_submit: true` / `allow_interrupt: true` も引き続き適用されます。
- **Herdr TUI（`tui`）**：
  - `run` は `backend_instance: "tui"`、明示的非空 `workspace_id`、非空文字列配列 `argv[]` が必須です（不足時は `invalid_params`）。`focus: false` でタブを作成し、`terminal_tui_creation_receipt` を保存してコマンドを送信します。
  - **最高グレードは `accepted`**：TUI RPC は完了を証明できないため、すべての TUI 書き込みは `ok: false`、`code: "delivery_accepted"`、`delivery_state: "accepted"`、`retryable: false`、`fallback_allowed: false`（および `creation_receipt_op_id`）として決済されます。
  - **置換ペインフェンス**：`send`・`keys`・`kill` は有効な作成受領証を 5 つの live ID（`pane_id`・ハッシュ化 `socket`・`endpoint_generation`・`object_generation`・`terminal_id`）と照合します。TUI 再起動やペイン置換（同一 `pane_id` 再利用を含む）時は `creation_receipt_missing`（`delivery_state: "not_delivered"`）で fail-closed 拒否し、置換後ペインへ書き込み RPC を一切送りません。
  - `runtime.backend` が `tui` の場合、従来の `herdr_prompt`・`herdr_since`・`herdr_skill` は引き続き従来の TUI モデルで動作します。
- **Herdr App / `herdr-core`（`hc`）**：
  - `list`/`get`/`read`/`search` に加え、受領証付き端末上で `delivered` グレードの `run`・`send`（`if` 条件必須）・`keys`（`allow_submit: true` / `allow_interrupt: true`）・`kill`（ローカルループバック限定、`client_request_id` 必須）・`rm` を提供します；`dispatch_agent` は非対応です（`agent_identity_unverifiable`：`herdr-core` に権威あるリアルタイムエージェント身元がないため）。
- **Superlogical Rex（`rex`）**：
  - 登録済み Unix ソケット上の `/api/control` へ `rex.control.v1` WebSocket で接続します（API リビジョン `12`〜`24`）。`run`・`send` は `delivered`、`keys`・`kill` は `accepted`（`delivery_accepted`）で決済されます。`send`・`keys`・`kill` は作成受領証（既存・ラベルのみは `creation_receipt_missing`）と明示的 `backend_instance` が必須です。読み取り専用スタイル付きスナップショット（`view.format`、`format: "html" | "vt"`、`plain_text: false`）および切り詰め後ページング（`view.blob_read`）は同一の `rex_ref_v1` と `object_generation` をバインドし、平文 `terminal.read` には影響しません。

## 外部端末の登録とリモートアドミッション

`tmux` と `Rex` のソケットは全機自動スキャンされません。`~/.config/herdr-mcp/config.json` に明示登録してください（書き込みを許可したい tmux エイリアスのみ `tmux_write_opt_in` に追加します）：

```json
{
  "runtime": {
    "port": 8772,
    "backend": "herdr-core"
  },
  "terminals": {
    "tmux": {
      "default": "/tmp/tmux-501/default"
    },
    "tmux_write_opt_in": [
      "default"
    ],
    "rex": {
      "main": "/path/to/rex/server.sock"
    },
    "remote_read_allowlist": {
      "default": {
        "objects": ["*"]
      }
    }
  }
}
```

リモートおよび Edge 呼び出しのアドミッション規則：

- **ローカルループバック呼び出し**：対応するすべての `herdr_mcp.terminal.*` 動詞（`pty` を含む）が許可されます；
- **非ループバック / Edge 経由の読み取り呼び出し**（`terminal.list`・`terminal.get`・`terminal.read`・`terminal.search`）：`terminals.remote_read_allowlist` への明示一致が必要です（既定は空で `local_loopback_required` により fail-closed）；
- **Edge 経由の書き込み呼び出し**：Core・TUI・Rex・オプトイン済み tmux に対する受領証ゲート付き `terminal.run`・`terminal.send`・`terminal.keys` のみ許可され、`terminal.kill`・`terminal.rm`・`terminal.put`・`terminal.exec`・`terminal.dispatch_agent`・すべての `pty` 操作は常にローカルループバック限定です（`local_loopback_required`）；
- **明示的 Core 観測読み取り**：`herdr_mcp.core.status`、`herdr_mcp.core.terminals.list`、`herdr_mcp.core.terminals.get`、`herdr_mcp.core.terminals.read` は `remote_read_allowlist` なしで Edge 呼び出しから観測可能です；
- **`none` モードのアドミッション**：`runtime.backend` が `none` の場合、組み込み `pty`（macOS/Linux/Windows）と登録済み `tmux` / `rex` エンドポイントは対応機能を維持し（`tmux` 書き込みは `tmux_write_opt_in` 必須）、`core:` / `tui:` セレクタや未選択/未登録の呼び出しは `terminal_runtime_not_configured` を返します。

## 次のステップ

- 単体設定とバックエンド切替：[手動インストール](install.md)
- 単一プロセスサービス移行と 1.5 アップグレード注記：[ランタイム自己更新](runtime-self-upgrade.md)
- 全設定キーとコマンド仕様：[CLI リファレンス](cli-reference.md)
- プロトコルと OS サポート境界：[プラットフォームサポートマトリクス](platform-support-matrix.md)
- `terminal_runtime_not_configured`・`write_opt_in_required`・`delivery_accepted` の切り分け：[トラブルシューティング](troubleshooting.md)
