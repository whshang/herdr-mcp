# CLI リファレンス

*ローカル `herdr-mcp` の運用管理、`hm` 端末操作、およびコントロールプレーンコマンド。*

| バイナリ / コマンド | 役割 | 入口と境界 |
| --- | --- | --- |
| `hm` | 日常の端末・ローカル Agent CLI | 26 個の端末/ファイル/実行コマンド（`hm --help`）。`herdr-mcp` へ暗黙フォールバックしない |
| `herdr-mcp` | コントロールプレーン・サービス・Edge・WebChat・BrowserPage CLI | ライフサイクル、`worker`、`connector`、`webchat`、`browser-page`、`continuity`、`memory`、`agent`、`mcp-stdio` |
| `hc` / `herdr-app` | Herdr App / `herdr-core` ネイティブ CLI | `hc ls/get/read/send/keys/wait`、`herdr-app ls/status/do`（素の `herdr-app` は禁止） |
| `herdr` | 従来の Herdr TUI CLI | `herdr workspace/tab/pane/agent list`（素の `herdr` は禁止） |
| `rex` | Superlogical Rex 端末 | `config.json` の `terminals.rex` に登録し、`rex:` / `rex_ref_v1|*` で指定 |

## 日常の端末 CLI：`hm`

`hm` はインストール済み `herdr-mcp` バイナリを共有します（Unix は `~/.local/bin/hm`、Windows は `hm.cmd`）。グローバルオプション：`--json`、`-h` / `--help`、`--on <device>`。

```bash
hm status
hm doctor
hm ls [--all] [selector]
hm run [--cwd <path>] -- <cmd...>
hm get <target>
hm read <target> [--history]
hm search [selector] <query>
hm attach <target> [--observe | --write] [--history <n>] [--allow-submit] [--allow-interrupt]
hm send <target> <text> [--if idle|working]
hm keys <target> <keys...> [--allow-submit] [--allow-interrupt]
hm interrupt <target>
hm wait <target> --for <text> [--timeout-ms <ms>]
hm put <target> <file>
hm label <target> <label>
hm kill <target> --confirm
hm rm <target> --confirm
hm agent dispatch ...
hm exec [--on <device>] -- <cmd...>
hm file read|write|edit [--on <device>] <path>
hm events [--since <cursor>] [--limit <n>]
hm schema [query]
hm device ls
hm permissions status|verify
hm help [command]
```

- **ターゲットプレフィックスと参照**：`core:<addr>`、`tui:<w:p>`、`tmux:%<pane>` / `tmux:<session>:<window>.<pane>`、`rex:<session>/<block>`、`pty:<id>`、および世代バインドされた `core_ref_v1|*`、`tui_ref_v1|*`、`tmux_ref_v1|*`、`rex_ref_v1|*`、`pty_ref_v1|*`（`hm terminal <subverb>` エイリアスも利用可能）。
- **安全ゲート**：`attach` は既定で読み取り専用 `--observe`（`--write` は受領証所有端末のみ、`Ctrl+\` でデタッチ）、`kill` / `rm` は `--confirm` 必須、`keys` は `Enter` に `--allow-submit`、`Ctrl+C` に `--allow-interrupt` が必須、`wait` は上限 20s でタイムアウト時 `checkpoint` を返します。
- **予定（`planned`）動詞**：`hm templates`、`hm agent inbox`、`hm machine ls` は現在 `planned` です（`hm permissions grant/setup` は `herdr-mcp` 側に残ります）。

## 日常のランタイム管理（`herdr-mcp`）

通常のユーザーパスは GitHub Release から導入したネイティブ Rust CLI です（グローバルオプション：`--instance NAME` / `-i NAME`、`--lang auto|en|zh|ja`）：

```bash
herdr-mcp --version
herdr-mcp install
herdr-mcp status [--verbose]
herdr-mcp doctor [--verbose|--json|--local]
herdr-mcp network repair
herdr-mcp mcp-stdio [--print-config]
herdr-mcp permissions <status [--json]|grant|setup [--upgrade-broker]|verify>
herdr-mcp update [check|apply [--with-worker|--force]|major-apply|major-rollback|cleanup-major-backup [--confirm]|repair|auto|status]
herdr-mcp worker <bootstrap|pair|self-claim|enroll|credential-repair|connect|update>
herdr-mcp profile check --file ./workstation-profile.json
herdr-mcp instance list
herdr-mcp instance reap <name> --confirm
herdr-mcp qualification <lock|unlock|status>
herdr-mcp rollback
herdr-mcp reinstall
herdr-mcp uninstall
```

- **`update` / `update apply`**：Runtime 単体の来歴検証付きアップグレード。進捗を stderr、JSON を stdout に出力します。設定済み Worker の `edgeVersion` が遅れている場合は終了コード 0 で `worker_update_required` と `next_action: herdr-mcp worker update` を通知します（対話型 TTY での `update apply --with-worker` のみ Worker 更新を連鎖実行します）。`update apply --force` は冪等/チャネルガードを明示的に上書きし、`update cleanup-major-backup [--confirm]` はメジャーアップグレードのバックアップをアーカイブし、`update repair` は非互換の新しい更新ストアを退避します。
- **`update major-apply` / `major-rollback`**：バイナリと SQLite の個別バックアップを伴う明示的スキーマ移行プリミティブ（管理下の `herdr_exec` セッション内では拒否）。
- **`update auto`**：macOS 既定の PROD + Stable インスタンス向け日次自動更新エントリポイント（`dev.herdr-mcp.auto-update`）。ダウングレードは `auto_update_skipped` で安全にスキップします。
- **`worker update` / `enroll` / `self-claim`**：既存フリートの Worker を公開 OAuth origin・DNS・Connector を変えずにインプレース更新します。`worker enroll --on <machine>` はリモート対応を確認したうえで `hc` の stdin 経由でペアリング資格情報を渡します。`worker self-claim` は再ペアリングなしで既存の登録済みデバイスに Ed25519 鍵ペアを紐付け、`worker pair` / `enroll` / `connect` の `--direct-only` は 10 分間の直連限定 Ed25519 ペアリングウィンドウを強制します（`--pairing-via-relay` とは排他）。
- **`profile check --file`**：読み取り専用のドリフト検証（`schema_version: 1`、`secrets_policy: "reauthorize"`）。能力インベントリがない場合は `herdr-mcp scan --probe` を実行します。
- **`reinstall` / `uninstall`**：macOS では `reinstall` が設定と資格情報を保持したままサービスを修復し、`uninstall` は所有するランタイム/設定（および update-fence tombstone）を削除しつつ `herdr`・拡張機能状態・Cloudflare リソース・Keychain・TCC を保持します。Linux では修復に `herdr-mcp install`、削除に `herdr-mcp service uninstall` を使用します。
- **`mcp-stdio` / `network repair`**：`mcp-stdio` はローカル stdio MCP ブリッジを提供します（`--print-config` でクライアント設定を出力）。`network repair` はローカルネットワーク/DNS ルーティング状態を診断・修復します。

## Agent・Continuity・Work Memory・ブラウザ制御

ローカルコーディングエージェントと運用者は以下の `herdr-mcp` コントロールプレーンコマンドを使用します：

```bash
herdr-mcp agent-skill <status|sync>
herdr-mcp continuity <search|resume> ...
herdr-mcp memory <resume|search> ...
herdr-mcp agent dispatch (<target> | --target <target>) <text> --parent <target> --idempotency-key <key> [--machine <label-or-id>] [--wait] [--timeout-ms N]
herdr-mcp agent dispatch --spawn-kind KIND [--spawn-keep] [--spawn-cwd P] <text> --idempotency-key <key>
herdr-mcp agent <status|ack|reclaim> <task_id>
herdr-mcp agent inbox [--workspace ID] [--parent TARGET] [--all] [--limit N]
herdr-mcp agent report --task-id ID --dispatch-id ID --kind heartbeat|worker_done [--turn-id ID] [--summary TEXT]
herdr-mcp agent gate <create|status|cancel|resolve> ...
herdr-mcp webchat <endpoints|resources|inspect|create|send|dispatch-status|stop|open|archive|archive-status|handoff> ...
herdr-mcp browser-page <lifecycle|action> --params-json JSON
herdr-mcp browser-page unknown <list|reconcile|archive> ...
```

- `webchat create` は `--required-app APP_KEYWORD`（ChatGPT のみ）に対応しています。`webchat send` は `--required-app` に非対応です。`webchat dispatch-status` は `--work-chain-id <id>` も受け付けます。
- `browser-page unknown` は未解決の BrowserPage ミューテーションを一覧・照合（`--verdict applied|not_applied --evidence TEXT --confirm`）・アーカイブします。

## セマンティックチャットルーティング

`herdr-mcp semantic` は Runtime のプロバイダ中立な `openai-chat` セマンティック設定・状態を通常の CLI として公開します（旧 `decision` / `decision-vercel` と `decide|choose|score` は廃止済みで、`config.json` 内の既存ルートは保持されたまま `retired` として報告されます）。

```bash
herdr-mcp semantic status
herdr-mcp semantic setup --name chat --url https://api.openai.com/v1/chat/completions --model gpt-4.1-mini
herdr-mcp semantic remove <route-name>
```

`setup` には `--name`・`--url`・`--model` が必須です（`--protocol openai-chat` のみ受理）。API キーは argv に渡せず、対話端末では非表示入力、自動化では stdin 1 行で渡します。`status --json` は API キーを一切返しません。

## ソース開発ランタイム：DEV / PROD

現在のランタイムには、安定した復旧ソースを失わずに `herdr-mcp` のソースをドッグフーディングするための明示的パスが 1 つ用意されています：

```bash
herdr-mcp dev status
herdr-mcp dev sync --dry-run
herdr-mcp dev sync
herdr-mcp dev rollback
```

- `dev status` は読み取り専用で、現在のチャネル・active/dev/prod 世代・ソースの来歴・`runtime/current` との整合性・固定 PROD スナップショットの検証結果・直近の `dev sync` の `last_transaction` を表示します。
- `dev sync --dry-run` はビルドや切り替えを行わず、予定されるトランザクションを表示します。
- `dev sync` は既定でクリーンな作業ツリーを要求し（`--allow-dirty` で明示的に許可）、`<version>-dev` をビルドして既存の PROD バイナリと SHA-256 を `~/.config/herdr-mcp/runtime/channels/prod/` に固定したうえで、Server・Native Host・`dev.herdr-mcp.link-prod` を整合させます。
- `dev rollback` は固定された PROD バイナリを検証して再インストールします。

DEV/PROD 切り替えはローカルのランタイムライフサイクル限定であり、Cloudflare Edge のデプロイや DNS/OAuth の変更は行いません。

## macOS 権限

```bash
herdr-mcp permissions status
herdr-mcp permissions grant
herdr-mcp permissions setup
herdr-mcp permissions verify
```

`status`（`--json` 対応）は `granted`・`denied`・`needs_setup`・`unknown`・`timeout` を返します。`grant` / `setup`（`--upgrade-broker` は明示的 broker 移行用）は可能な場合**フルディスクアクセス**画面を開きますが、macOS 上での明示的なユーザー許可が依然として必要です。`verify` は安定した broker（`herdr-mcp-broker`）経由で保護パスを確認します。

## 機能発見：`scan`

`doctor` は**「このインストールは健全か？」**に答え、既定ではローカルの健全性・Edge 到達性・スキップされたリモート Connector 認証・要注意項目のみを簡潔に表示します（`--verbose` で詳細層、`--json` で JSON、`--local` で許可リスト済みプロセス/ループバックポート/設定 mtime の読み取り専用スナップショット。`state.db` や秘密は含みません）。`scan` は**「ワークステーション上で実際に証拠づけられたローカル Agent 機能は何か？」**に答えます。

```bash
herdr-mcp scan
herdr-mcp scan --json
herdr-mcp scan --probe
herdr-mcp scan --refresh --probe
```

`scan` は `agent.list`・`server.agent_manifests`・`herdr agent start --help` と `PATH` 検索を組み合わせ、クリア済み環境で有界の `--version` / `--probe`（`--help`）を実行します。`herdr_inspect.capability_inventory.available_agents` は既定で検出された全種別を公開します（`HERDR_MCP_AGENT_ALLOW` で制限可能）。

### Web planner 向けの動的プランニング助言

現在のワークステーション Runtime Execution Contract は epoch 7 / 18 tools、公開 Edge 契約は epoch 8 / 19 actions です。段階的 `herdr_skill` は `herdr_call` 経由で読み取り専用メソッドを公開します：

```text
herdr_call(
  method="herdr_mcp.planning.advise",
  params={
    "project_root":"/path/to/project",
    "requires_code_edit":true,
    "requires_shell":true,
    "independent_units":2,
    "ownership_isolated":true
  }
)
```

結果は証拠と判断を分離して返します（互換/拒否された稼働中 worker、起動可能な Agent 種別、直接決定論的オプション、並列化の機会、workspace/pane/worktree リソース事実）。

### GitHub PR / Auto-merge の最新状態

Runtime は `herdr_call` 経由でもう 1 つの読み取り専用ローカルメソッド（`source=local_gh_api`、`fresh=true`、`cache_policy=bypass_connector_cache`）を公開します：

```text
herdr_call(
  method="herdr_mcp.github.status",
  params={
    "project_root":"/path/to/project",
    "pr_number":284,
    "previous_fingerprint":"sha256:..."
  }
)
```

認証済み `gh` CLI で GitHub を読み取り（`origin` が `github.com` の管理対象 Git ルートが必須）、決定論的 `fingerprint` と任意の `wait_ms: 20000` アクティブ監視を返します。

## Connector と Automation 資格情報

対話型 Connector は登録済みデバイスの制御チャネルから承認・失効させます：

```bash
herdr-mcp connector approve <approval-request-id>
herdr-mcp connector list
herdr-mcp connector inspect <connector-id|approval-request-id> [--json]
herdr-mcp connector revoke <connector-id> --confirm
herdr-mcp connector client create --name NAME --redirect-uri HTTPS_URL [--token-auth client_secret_post|client_secret_basic] [--json]
herdr-mcp connector client <list [--all]|inspect <client-id>|rotate <client-id> --confirm|revoke <client-id> --confirm> [--json]
herdr-mcp connector planner-control list | <approve|revoke> <request-id> --confirm
herdr-mcp connector label <connector-id> <platform-account>
herdr-mcp connector label <connector-id> --clear
herdr-mcp connector webchat-control <allow|deny> <connector-id> <device-id> <endpoint-ref> <provider> --confirm
herdr-mcp connector webchat-control allow-device <connector-id-or-platform-account> <device-id> --confirm
herdr-mcp connector webchat-control deny-device <connector-id-or-platform-account> <device-id> --confirm
herdr-mcp connector page-assist <allow|deny> <connector-id> <device-id> <endpoint-ref> --confirm
herdr-mcp connector page-assist orphans [list] [--device-id <device-id>]
herdr-mcp connector page-assist migrate --from <connector-id> --to <connector-id> [--idempotency-key <key>] [--plan-digest <digest>] [--confirm]
```

GitLab CI などの無人呼び出し元には、個別に失効可能な Automation Client（`client_id` + `client_secret`、OAuth `client_credentials`）を使用します：

```bash
herdr-mcp automation create --name "gitlab:group/project:prod" --device <device-id-or-unique-name>
herdr-mcp automation list
herdr-mcp automation rotate <svc_client_id> --confirm
herdr-mcp automation revoke <svc_client_id> --confirm
```

`HERDR_MCP_TOKEN` はローカル TCP ランタイム専用の bearer であり、ChatGPT や GitLab CI には使用しません。[ChatGPT Connector](chatgpt-connector.md)を参照してください。

## ヘルスとログ

```bash
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8772/
herdr-mcp status
```

ランタイムログは `~/.config/herdr-mcp/` に出力されます：

```bash
tail -f ~/.config/herdr-mcp/server.log                  # runtime server
tail -f ~/.config/herdr-mcp/health-watchdog.log         # watchdog probes
tail -f ~/.config/herdr-mcp/link-prod.launchd.out.log   # production Link (macOS)
```

ループバック上の `/mcp` は既定で `local_auth=loopback_open` を使用し、ループバック `Host` と未指定またはループバック `Origin` を持つローカルピアからのリクエストを bearer なしで受け入れます。非ループバックや Edge 経路は完全な認証を維持し、明示的な静的 bearer 構成時は `HERDR_MCP_TOKEN` も利用できます。公式ブラウザ拡張機能は Chromium Native Messaging 経由で mode-`0600` の `extension.sock` に接続し、ブラウザ側が付与した `Authorization` を除去します。

## Watchdog

macOS はソースチェックアウト内の `bin/watchdog.sh` で管理されるオプトインの定期ヘルス watchdog（`dev.herdr-mcp.health-watchdog`）に対応しています：

```bash
bin/watchdog.sh once        # run one /health probe now + update state file
bin/watchdog.sh status      # read the saved state file; no new probe
bin/watchdog.sh install     # install/reload the LaunchAgent
bin/watchdog.sh uninstall   # unload and remove the LaunchAgent
```

## UI 言語

```bash
herdr-mcp lang auto
herdr-mcp lang en
herdr-mcp lang zh
herdr-mcp lang ja
```

`--lang en|zh|ja` を任意の `herdr-mcp` 呼び出しに指定すると 1 回限りで出力言語を切り替えられます。ブラウザ拡張機能も英語・簡体字中国語・日本語に対応しています。

## ブラウザ Native Messaging ホストと拡張機能

```bash
herdr-mcp native-host install
herdr-mcp native-host use standalone
herdr-mcp native-host status
herdr-mcp native-host use standalone --user-data-dir /home/box/chrome-profile/Fork-2
herdr-mcp native-host install --user-data-dir /home/box/chrome-profile/Fork-2 --user-data-dir /home/box/chrome-profile/Fork-3
herdr-mcp extension standalone <install [--ref REF] [--path PATH]|status>
```

macOS と Linux で STORE / STANDALONE / DEV 向けの Chromium ホスト `dev.herdr.mcp` を登録します（`extension standalone` はスタンドアロン展開版を管理します）。詳細は[ブラウザ拡張機能](extension.md)を参照してください。

```text
Chrome extension
  ↓ Native Messaging
native host
  ↓ local Unix socket
herdr-mcp runtime
```

## Cloudflare Edge 資格情報

```bash
bin/herdr-cloudflare-token --zone example.com --dry-run
bin/herdr-cloudflare-token --zone example.com
bin/herdr-cloudflare-token --zone example.com --verify-only
bin/herdr-cloudflare-token --zone example.com --rotate
```

最小権限の扱いは[Cloudflare Edge 資格情報](cloudflare-edge-token.md)を参照してください。

## Custom Domain 操作

```bash
bin/herdr-cloudflare-domain preflight
bin/herdr-cloudflare-domain status
bin/herdr-cloudflare-domain attach
bin/herdr-cloudflare-domain watch
bin/herdr-cloudflare-domain detach
```

旧 CNAME/Tunnel 移行専用：

```bash
bin/herdr-custom-domain-cutover preflight
bin/herdr-custom-domain-cutover run
```

詳細は[Cloudflare Edge デプロイ](cloudflare-edge-deployment.md)を参照してください。

## Runtime A/B

```bash
bin/herdr-runtime-generation status

bin/herdr-runtime-generation register \
  --generation <id> \
  --endpoint http://127.0.0.1:8773/mcp \
  --runtime-version <version>

bin/herdr-runtime-generation activate --generation <id>
bin/herdr-runtime-generation rollback
bin/herdr-runtime-generation remove --generation <id>
```

詳細は[Runtime A/B](runtime-self-upgrade.md)を参照してください。

## 自己更新と Config

```bash
herdr-mcp update check
herdr-mcp update apply
herdr-mcp config [path|show|init [--edge-origin https://host]|set-edge-origin https://host]
herdr-mcp artifact import --url HTTPS_URL --path PROJECT_PATH [--sha256 HEX] [--capability-env NAME | --signed-url] [--overwrite] [--confirm-dirty] [--confirm-busy]
```

## Workstation Link と高度なデーモン

本番 Link は Rust ランタイムが所有・管理します（`herdr-mcp link <status|run|install|uninstall|cutover|seal|migrate-runtime-control>`）。廃止された Node `bin/herdr-link` は同梱されなくなりました。高度なデーモン操作：`herdr-mcp service <install|status|start|stop|restart|rollback|uninstall>`、`herdr-mcp tcc-broker <install [--force]|status|uninstall>`、`herdr-mcp herdr-supervisor <install|status|enable|disable|start|stop|uninstall>`、`herdr-mcp host run [--port 8873]`。

## 単一プロセスホスト移行

```bash
herdr-mcp host migrate --dry-run
herdr-mcp host migrate --execute
herdr-mcp host migrate --execute --force
herdr-mcp host migrate --execute --app
herdr-mcp host migrate --restore-bare
herdr-mcp host migrate --restore-split
herdr-mcp service rollback --restore-split
```

macOS では `herdr-mcp host migrate` が分割 LaunchAgent を単一の保護ホストプロセス（`herdr-mcp host run`）へ移行します。`--dry-run` は事前確認、`--execute` は切替実行（`--force` は TCC 一時停止を上書き、`--app` は署名済み `~/Applications/Herdr MCP.app` / `single_host_app_v1` へ切替）、`--restore-bare` は保存済み App 導入前の素の `single_host_v1` 世代へ復元、`--restore-split` は分割構成へ戻します。Linux と Windows では `host migrate` は非対応で、`herdr-mcp service rollback --restore-split` で明示的に分割構成へ戻します（Windows では `state.db` に基づく `herdr-mcp service rollback` も利用可能）。詳細は[ランタイムアップグレード](runtime-self-upgrade.md)を参照してください。

## 主な `config.json` フィールド（単体モードと端末チャネル）

`~/.config/herdr-mcp/config.json` は単体動作、プロジェクトルート、任意の端末チャネルを制御します（[端末チャネルと単体動作モード](terminal-channels.md)参照）：

| フィールド | 説明 |
| --- | --- |
| `runtime.backend` | `none`（`herdr` 未導入時の既定。macOS/Linux/Windows 組み込み `pty` と登録済み `tmux`/`rex` を維持）\| `herdr-core` \| `tui`（`herdr` 検出時の既定）。暗黙フォールバックなし |
| `runtime.herdr_core_socket` | 任意の明示的 `herdr-core` ソケットパス |
| `workspace_roots` | `none` モードで許可する既存正規絶対ディレクトリの配列（`$HOME` ルート・秘密パス・macOS TCC フォルダは除外） |
| `terminals.tmux` | ローカル `tmux`（`3.3`+）エンドポイントを登録する `alias -> socket_path` マップ |
| `terminals.tmux_write_opt_in` | 書き込み（`run`/`send`/`keys`/`kill`）を許可する登録済み `tmux` エイリアス配列（既定は空、`write_opt_in_required`） |
| `terminals.rex` | ローカル Superlogical `Rex` ソケットを登録する `alias -> socket_path` マップ |
| `terminals.remote_read_allowlist` | 非ループバック / Edge からの読み取り専用 `herdr_mcp.terminal.{list,get,read,search}` 用許可リスト（既定は空で `local_loopback_required` で拒否） |

## 主な環境変数

| 変数 | 既定値 | 用途 |
|---|---|---|
| `HERDR_MCP_PORT` | `8772` | ローカルランタイム HTTP ポート |
| `HERDR_MCP_TOKEN` | 空 | ローカル curl/Cursor 用 bearer（ChatGPT には不要） |
| `HERDR_MCP_BASE_URL` | 空 | 公開 OAuth/MCP origin（`/mcp` なし） |
| `HERDR_SOCKET_PATH` | `~/.config/herdr/herdr.sock` | Herdr Socket API |
| `HERDR_MCP_READONLY` | 無効 | ミューテーションを無効化 |
| `HERDR_MCP_WRITE_ROOTS` | 管理対象ルート | 書き込み可能プロジェクトを制限 |
| `HERDR_MCP_AGENT_ALLOW` | 検出された全 Agent | inspect/since での Agent 可視性を任意制限 |
| `HERDR_SKILL_NETWORK` | 有効 | `0` で同梱スキルのみ使用 |

## コマンド早見表

| 目的 | コマンド |
|---|---|
| 日常の端末操作 | `hm ls` / `hm read` / `hm run` / `hm send` |
| ランタイム状態 | `herdr-mcp status` |
| ログの追跡 | `tail -f ~/.config/herdr-mcp/server.log` |
| 現在のソースを DEV ランタイムとして検証 | `herdr-mcp dev sync` |
| DEV/PROD の来歴を確認 | `herdr-mcp dev status` |
| DEV から固定済み PROD に戻す | `herdr-mcp dev rollback` |
| ブラウザブリッジを導入 | `herdr-mcp native-host install` |
| Cloudflare 権限の事前確認 | `bin/herdr-cloudflare-token ... --dry-run` |
| A/B 状態の確認 | `bin/herdr-runtime-generation status` |
| ランタイムのロールバック | `bin/herdr-runtime-generation rollback` |
| Custom Domain の確認 | `bin/herdr-cloudflare-domain status` |
