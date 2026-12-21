# CLI 参考

*本机 `herdr-mcp` 运维管理、`hm` 终端日常操作与控制面命令。*

| 二进制 / 命令 | 定位 | 入口与边界 |
| --- | --- | --- |
| `hm` | 日常终端与本地 Agent CLI | 26 个终端/文件/命令操作（`hm --help`）；绝不静默透传至 `herdr-mcp` |
| `herdr-mcp` | 控制面、服务、Edge、WebChat 与 BrowserPage CLI | 生命周期、`worker`、`connector`、`webchat`、`browser-page`、`continuity`、`memory`、`agent`、`mcp-stdio` |
| `hc` / `herdr-app` | Herdr App / `herdr-core` 原生 CLI | `hc ls/get/read/send/keys/wait`、`herdr-app ls/status/do`（勿裸跑 `herdr-app`） |
| `herdr` | 传统 Herdr TUI CLI | `herdr workspace/tab/pane/agent list`（勿裸跑 `herdr`） |
| `rex` | Superlogical Rex 终端 | 通过 `config.json` 的 `terminals.rex` 登记，使用 `rex:` / `rex_ref_v1|*` 寻址 |

## 日常终端 CLI：`hm`

`hm` 与已安装的 `herdr-mcp` 共用同一二进制（Unix 为 `~/.local/bin/hm`，Windows 为 `hm.cmd`）。全局参数：`--json`、`-h` / `--help` 与 `--on <device>`。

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

- **目标前缀与引用**：`core:<addr>`、`tui:<w:p>`、`tmux:%<pane>` / `tmux:<session>:<window>.<pane>`、`rex:<session>/<block>`、`pty:<id>`，以及代次绑定的 `core_ref_v1|*`、`tui_ref_v1|*`、`tmux_ref_v1|*`、`rex_ref_v1|*`、`pty_ref_v1|*`（同时支持 `hm terminal <subverb>` 别名）。
- **安全门禁**：`attach` 默认只读 `--observe`（`--write` 限回执所有；`Ctrl+\` 脱离）；`kill` 与 `rm` 必须传 `--confirm`；`keys` 提交 `Enter` 需 `--allow-submit`、中断 `Ctrl+C` 需 `--allow-interrupt`；`wait` 上限 20s，超时返回 `checkpoint`。
- **规划中动词**：`hm templates`、`hm agent inbox` 与 `hm machine ls` 当前为 `planned`（`hm permissions grant/setup` 保留在 `herdr-mcp`）。

## 日常管理：`herdr-mcp`

正常用户路径是从 GitHub Release 安装的原生 Rust CLI（全局参数：`--instance NAME` / `-i NAME`、`--lang auto|en|zh|ja`）：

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

- **`update` / `update apply`**：仅升级本机 Runtime 并校验来源证明，进度输出到 stderr，最终 JSON 输出到 stdout。当已配置 Worker 的 `edgeVersion` 落后时，Runtime 升级仍正常退出 0 并提示 `worker_update_required` 与 `next_action: herdr-mcp worker update`（仅交互式终端中的 `update apply --with-worker` 会串联执行 Worker 更新）。`update apply --force` 显式覆盖幂等/渠道守卫；`update cleanup-major-backup [--confirm]` 归档大版本升级备份；`update repair` 归档不兼容的更新版本库。
- **`update major-apply` / `major-rollback`**：带私有二进制与 SQLite 备份的显式 schema 跨版本升级原语（在受管 `herdr_exec` 会话中拒绝执行）。
- **`update auto`**：macOS 默认 PROD + Stable 实例上的每日自动更新入口（`dev.herdr-mcp.auto-update`），遇到降级时以 `auto_update_skipped` 安全跳过。
- **`worker update` / `enroll` / `self-claim`**：原地协调已有 fleet 的 Worker，保持公网 OAuth origin、DNS 与 Connectors 不变；`worker enroll --on <machine>` 先探测远端支持再经 `hc` stdin 传递配对凭据；`worker self-claim` 可在不重新配对的情况下为当前已登记设备绑定 Ed25519 密钥对，`worker pair` / `enroll` / `connect` 上的 `--direct-only` 用于强制 10 分钟直连限定 Ed25519 配对窗口（与 `--pairing-via-relay` 互斥）。
- **`profile check --file`**：只读漂移校验（`schema_version: 1`、`secrets_policy: "reauthorize"`）；若缺少能力清单，先运行 `herdr-mcp scan --probe`。
- **`reinstall` / `uninstall`**：在 macOS 上，`reinstall` 修复受管服务并保留配置与凭据，`uninstall` 清理强拥有的本机运行时/配置状态（并写入 update-fence 墓碑），同时保留 `herdr`、扩展状态、Cloudflare 资源、Keychain 与 TCC；在 Linux 上修复用 `herdr-mcp install`，卸载用 `herdr-mcp service uninstall`。
- **`mcp-stdio` / `network repair`**：`mcp-stdio` 提供本机 stdio MCP 桥接（`--print-config` 输出客户端配置）；`network repair` 诊断并修复本机网络/DNS 路由状态。

## Agent、Continuity、Work Memory 与浏览器控制

本地编码 Agent 与操作者使用以下 `herdr-mcp` 控制面命令：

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

- `webchat create` 支持 `--required-app APP_KEYWORD`（仅 ChatGPT）；`webchat send` 不支持 `--required-app`。`webchat dispatch-status` 也支持 `--work-chain-id <id>`。
- `browser-page unknown` 用于列出、对账（`--verdict applied|not_applied --evidence TEXT --confirm`）或归档未决定的 BrowserPage 变更。

## 语义 Chat 路由

`herdr-mcp semantic` 将 Runtime 中与具体提供商解耦的 `openai-chat` 语义配置与状态暴露为常规 CLI（旧版 `decision` / `decision-vercel` 与 `decide|choose|score` 已退役；`config.json` 中已有的旧路由会完整保留并报告为 `retired`）。

```bash
herdr-mcp semantic status
herdr-mcp semantic setup --name chat --url https://api.openai.com/v1/chat/completions --model gpt-4.1-mini
herdr-mcp semantic remove <route-name>
```

`setup` 要求 `--name`、`--url` 与 `--model`（仅接受 `--protocol openai-chat`）。API key 绝不通过 argv 传入：交互终端使用隐藏输入，自动化可经 stdin 传入单行。`status --json` 为机器可读输出且绝不返回 API key。

## 源码开发 Runtime：DEV / PROD

当前运行时提供单一显式路径用于源码 dogfooding，并保留稳定的恢复基线：

```bash
herdr-mcp dev status
herdr-mcp dev sync --dry-run
herdr-mcp dev sync
herdr-mcp dev rollback
```

- `dev status` 为只读查询，报告当前通道、active/dev/prod 代次、源码仓库/分支/提交/脏状态、`runtime/current` 状态一致性、固定 PROD 快照校验以及最近一次真实 `dev sync` 的 `last_transaction`。
- `dev sync --dry-run` 展示计划事务，不编译也不切换运行状态。
- `dev sync` 默认要求干净的工作区（`--allow-dirty` 为显式覆盖），构建 `<version>-dev`，将现有 PROD 二进制与 SHA-256 固定到 `~/.config/herdr-mcp/runtime/channels/prod/`，并协调 Server、Native Host 与 `dev.herdr-mcp.link-prod`。
- `dev rollback` 校验并重新安装已固定的 PROD 二进制。

DEV/PROD 切换仅限本机运行时生命周期，不部署 Cloudflare Edge，不改动 DNS/OAuth，也不创建第三个持久测试环境。

## macOS 权限

```bash
herdr-mcp permissions status
herdr-mcp permissions grant
herdr-mcp permissions setup
herdr-mcp permissions verify
```

`status`（支持 `--json`）返回 `granted`、`denied`、`needs_setup`、`unknown` 或 `timeout`。`grant` / `setup`（`--upgrade-broker` 用于显式迁移 broker）会尽量打开**完全磁盘访问权限**面板，但仍需用户显式授权。`verify` 通过稳定 broker（`herdr-mcp-broker`）验证受保护路径。

## Agent 能力发现：`scan`

`doctor` 回答**“当前安装是否健康？”**，默认输出精简的人类摘要：本机健康、Edge 可达性、跳过的远端 Connector 鉴权以及需要注意的异常项；`herdr-mcp doctor --verbose` 输出完整分层证据，`herdr-mcp doctor --json` 输出 JSON，`herdr-mcp doctor --local` 打印单跳本机快照（白名单进程、回环端口与配置 mtime；仅元数据，绝不含 `state.db` 或秘密）。`scan` 回答**“工作站上实际具备哪些可验证的本地 Agent 能力？”**。

```bash
herdr-mcp scan
herdr-mcp scan --json
herdr-mcp scan --probe
herdr-mcp scan --refresh --probe
```

`scan` 结合 `agent.list`、`server.agent_manifests` 与 `herdr agent start --help` 及 `PATH` 搜索，在清空环境的子进程中执行有界 `--version` / `--probe`（`--help`）探测。`herdr_inspect.capability_inventory.available_agents` 默认暴露发现到的可用类型（可通过 `HERDR_MCP_AGENT_ALLOW` 收窄可见范围）。

### Web planner 的动态规划建议

当前工作站 Runtime Execution Contract 为 epoch 7 / 18 tools，公网 Edge 契约为 epoch 9 / 19 actions。渐进式 `herdr_skill` 通过现有 `herdr_call` 暴露只读方法：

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

返回结果将事实证据与决策分离：兼容/被拒的活跃 worker、已验证可启动的 Agent 类型、直接确定性执行选项、并行机会以及 workspace/pane/worktree 资源事实。

### GitHub PR / Auto-merge 新鲜状态

Runtime 还通过 `herdr_call` 暴露只读本地方法（`source=local_gh_api`、`fresh=true`、`cache_policy=bypass_connector_cache`）：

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

通过本机已鉴权的 `gh` CLI 读取 GitHub（项目根目录必须是 `origin` 位于 `github.com` 的受管 Git 根目录），返回确定性 `fingerprint` 并支持 `wait_ms: 20000` 主动监控等待。

## Connector 与 Automation 凭据

交互式 Connector 在任意已登记设备上批准或吊销：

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

无人值守调用方（如 GitLab CI）使用可独立吊销的 Automation Clients（`client_id` + `client_secret`，OAuth `client_credentials`）：

```bash
herdr-mcp automation create --name "gitlab:group/project:prod" --device <device-id-or-unique-name>
herdr-mcp automation list
herdr-mcp automation rotate <svc_client_id> --confirm
herdr-mcp automation revoke <svc_client_id> --confirm
```

`HERDR_MCP_TOKEN` 仅用于本机 TCP 运行时 bearer，绝不放入 ChatGPT 或 GitLab CI。详见 [ChatGPT Connector](chatgpt-connector.md)。

## 日志与健康检查

```bash
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8772/
herdr-mcp status
```

运行时日志位于 `~/.config/herdr-mcp/`：

```bash
tail -f ~/.config/herdr-mcp/server.log                  # runtime server
tail -f ~/.config/herdr-mcp/health-watchdog.log         # watchdog probes
tail -f ~/.config/herdr-mcp/link-prod.launchd.out.log   # production Link (macOS)
```

在回环地址上，`/mcp` 默认使用 `local_auth=loopback_open`：来自回环 peer 且携带回环 `Host` 及无/回环 `Origin` 的请求免 bearer 放行；非回环或 Edge 路径保持全量鉴权，配置显式静态 bearer 时仍可使用 `HERDR_MCP_TOKEN`。官方浏览器扩展通过 Chromium Native Messaging 连接权限为 mode-`0600` 的 `extension.sock` 可信 IPC 路径，且会剥离浏览器传入的 `Authorization`。

## Watchdog

macOS 支持可选的周期性健康守护（`dev.herdr-mcp.health-watchdog`），由源码检出中的 `bin/watchdog.sh` 管理：

```bash
bin/watchdog.sh once        # run one /health probe now + update state file
bin/watchdog.sh status      # read the saved state file; no new probe
bin/watchdog.sh install     # install/reload the LaunchAgent
bin/watchdog.sh uninstall   # unload and remove the LaunchAgent
```

## UI 语言

```bash
herdr-mcp lang auto
herdr-mcp lang en
herdr-mcp lang zh
herdr-mcp lang ja
```

在任意 `herdr-mcp` 命令中传入 `--lang en|zh|ja` 可临时覆盖本次输出语言。浏览器扩展同样支持英文、简体中文与日文。

## 浏览器 Native Messaging Host 与扩展

```bash
herdr-mcp native-host install
herdr-mcp native-host use standalone
herdr-mcp native-host status
herdr-mcp native-host use standalone --user-data-dir /home/box/chrome-profile/Fork-2
herdr-mcp native-host install --user-data-dir /home/box/chrome-profile/Fork-2 --user-data-dir /home/box/chrome-profile/Fork-3
herdr-mcp extension standalone <install [--ref REF] [--path PATH]|status>
```

在 macOS 与 Linux 上为 STORE / STANDALONE / DEV 注册 Chromium 宿主 `dev.herdr.mcp`（`extension standalone` 用于管理独立解包版本）。详见 [浏览器扩展](extension.md)。

```text
Chrome extension
  ↓ Native Messaging
native host
  ↓ local Unix socket
herdr-mcp runtime
```

## Cloudflare Edge 凭据

```bash
bin/herdr-cloudflare-token --zone example.com --dry-run
bin/herdr-cloudflare-token --zone example.com
bin/herdr-cloudflare-token --zone example.com --verify-only
bin/herdr-cloudflare-token --zone example.com --rotate
```

最小权限管理详见 [Cloudflare Edge 凭据](cloudflare-edge-token.md)。

## Custom Domain 操作

```bash
bin/herdr-cloudflare-domain preflight
bin/herdr-cloudflare-domain status
bin/herdr-cloudflare-domain attach
bin/herdr-cloudflare-domain watch
bin/herdr-cloudflare-domain detach
```

仅限旧版 CNAME/Tunnel 迁移：

```bash
bin/herdr-custom-domain-cutover preflight
bin/herdr-custom-domain-cutover run
```

详见 [Cloudflare Edge 部署](cloudflare-edge-deployment.md)。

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

详见 [Runtime A/B](runtime-self-upgrade.md)。

## Self Update 与 Config

```bash
herdr-mcp update check
herdr-mcp update apply
herdr-mcp config [path|show|init [--edge-origin https://host]|set-edge-origin https://host]
herdr-mcp artifact import --url HTTPS_URL --path PROJECT_PATH [--sha256 HEX] [--capability-env NAME | --signed-url] [--overwrite] [--confirm-dirty] [--confirm-busy]
```

## Workstation Link 与高级守护进程

生产 Link 由 Rust 运行时拥有并管理（`herdr-mcp link <status|run|install|uninstall|cutover|seal|migrate-runtime-control>`）；已退役的 Node `bin/herdr-link` 已移除。高级守护进程命令：`herdr-mcp service <install|status|start|stop|restart|rollback|uninstall>`、`herdr-mcp tcc-broker <install [--force]|status|uninstall>`、`herdr-mcp herdr-supervisor <install|status|enable|disable|start|stop|uninstall>`、`herdr-mcp host run [--port 8873]`。

## 单进程宿主迁移

```bash
herdr-mcp host migrate --dry-run
herdr-mcp host migrate --execute
herdr-mcp host migrate --execute --force
herdr-mcp host migrate --execute --app
herdr-mcp host migrate --restore-bare
herdr-mcp host migrate --restore-split
herdr-mcp service rollback --restore-split
```

在 macOS 上，`herdr-mcp host migrate` 将拆分 LaunchAgents 收敛为单一受保护宿主进程（`herdr-mcp host run`）：`--dry-run` 只读预检，`--execute` 执行切换（`--force` 跳过 TCC 暂停；`--app` 切换至签名的 `~/Applications/Herdr MCP.app` / `single_host_app_v1`），`--restore-bare` 恢复保存的 App 前裸 `single_host_v1` 代次，`--restore-split` 回退为拆分 LaunchAgents。Linux 与 Windows 不支持 `host migrate`，通过 `herdr-mcp service rollback --restore-split` 显式恢复拆分拓扑（Windows 另提供基于 `state.db` 的 `herdr-mcp service rollback`）。详见 [Runtime 升级](runtime-self-upgrade.md)。

## `config.json` 核心配置（独立模式与多终端）

`~/.config/herdr-mcp/config.json` 控制独立运行、项目根目录与可选终端渠道（详见 [终端渠道与独立模式](terminal-channels.md)）：

| 字段 | 说明 |
| --- | --- |
| `runtime.backend` | `none`（无 `herdr` 时新装默认；保留 macOS/Linux/Windows 内置 `pty` 及已登记 `tmux`/`rex` 端点）\| `herdr-core` \| `tui`（检测到 `herdr` 时默认）；绝不静默回退 |
| `runtime.herdr_core_socket` | 可选的显式 `herdr-core` socket 路径 |
| `workspace_roots` | `none` 模式下允许的规范绝对目录数组（排除 `$HOME` 根目录、敏感路径与 macOS TCC 目录） |
| `terminals.tmux` | `alias -> socket_path` 映射，登记本机 `tmux`（`3.3`+）端点 |
| `terminals.tmux_write_opt_in` | 允许接收写入（`run`/`send`/`keys`/`kill`）的已登记 `tmux` 别名数组；默认空（`write_opt_in_required`） |
| `terminals.rex` | `alias -> socket_path` 映射，登记本机 Superlogical `Rex` socket |
| `terminals.remote_read_allowlist` | 非回环 / Edge 只读 `herdr_mcp.terminal.{list,get,read,search}` 白名单（默认空，以 `local_loopback_required` 失败关闭） |

## 常用环境变量

| 变量 | 默认值 | 用途 |
|---|---|---|
| `HERDR_MCP_PORT` | `8772` | 本机运行时 HTTP 端口 |
| `HERDR_MCP_TOKEN` | 空 | 本机 curl/Cursor bearer；勿用于 ChatGPT |
| `HERDR_MCP_BASE_URL` | 空 | 公网 OAuth/MCP origin，不带 `/mcp` |
| `HERDR_SOCKET_PATH` | `~/.config/herdr/herdr.sock` | Herdr Socket API |
| `HERDR_MCP_READONLY` | 关 | 禁用写操作 |
| `HERDR_MCP_WRITE_ROOTS` | 受管根目录 | 限制可写项目范围 |
| `HERDR_MCP_AGENT_ALLOW` | 全部已发现 Agent | 可选限制 inspect/since 中的 Agent 可见性 |
| `HERDR_SKILL_NETWORK` | 开 | `0` 时仅使用内置 skill |

## 命令怎么选

| 目标 | 命令 |
|---|---|
| 日常终端操作 | `hm ls` / `hm read` / `hm run` / `hm send` |
| 运行时状态 | `herdr-mcp status` |
| 跟踪日志 | `tail -f ~/.config/herdr-mcp/server.log` |
| 将当前源码作为 DEV 运行时验证 | `herdr-mcp dev sync` |
| 检查 DEV/PROD 来源 | `herdr-mcp dev status` |
| 从 DEV 退回固定的 PROD | `herdr-mcp dev rollback` |
| 安装浏览器桥接 | `herdr-mcp native-host install` |
| 预检 Cloudflare 权限 | `bin/herdr-cloudflare-token ... --dry-run` |
| 检查 A/B 状态 | `bin/herdr-runtime-generation status` |
| 回滚运行时 | `bin/herdr-runtime-generation rollback` |
| 检查 Custom Domain | `bin/herdr-cloudflare-domain status` |
