# 终端渠道与独立运行模式

*herdr-mcp 1.6.0 是面向多种现代终端渠道的通用服务，不再绑定 Herdr TUI：可独立安装运行，并按统一协议接入内置 `pty`、Herdr App（`herdr-core`）、Herdr TUI、Rex 与 tmux，同时诚实区分结果等级。*

> **版本说明：** Cargo 包版本为 `1.6.0`。本页说明的技术行为均已对照当前 `main` 源码核对（`crates/herdr-mcp/src/terminal_router.rs` 的 `TERMINAL_VERB_DESCRIPTORS`、`crates/herdr-mcp/src/pty_terminal.rs`、`crates/herdr-mcp/src/config.rs` 与 `crates/herdr-mcp/src/runtime_adapter.rs`）。

## 独立通用服务：`runtime.backend` 与 `workspace_roots`

`herdr-mcp` 可以单独安装和运行，不要求预先安装任何外部终端软件。配置文件 `~/.config/herdr-mcp/config.json` 中的 `runtime.backend` 接受三个显式值，相互之间绝不静默回退：

| `runtime.backend` 值 | 定位 | 适用场景 |
| --- | --- | --- |
| `none` | **独立通用模式（无传统主终端）** | 不使用 `tui` 或 `herdr-core` 作为主后端；通过 `workspace_roots`、本机内置 `pty`（macOS/Linux/Windows）及显式登记的 `tmux` / `rex` 端点工作 |
| `herdr-core` | **Herdr App（`hc`）主模式** | 以 `herdr-core` socket 作为主运行时 |
| `tui` | **Herdr TUI 模式** | 沿用传统 `herdr` CLI 与 `herdr server` 持久工作区 |

全新安装写入默认配置时，只有本机 `PATH` 中确实存在 `herdr` 可执行文件才会自动选 `tui`；否则默认写入 `none`。

在 `none` 模式下，通过 `config.json` 的 `workspace_roots` 声明允许访问的项目根目录：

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

`none` 模式下可用与受限范围：

- `workspace_roots` 必须是非空、绝对路径、无 `..`、已存在的规范目录（禁止 `HOME` 根目录及其祖先目录、敏感目录，以及 macOS TCC 受保护目录 `Documents`、`Desktop`、`Downloads`）；
- **15 / 18 个公共工具直接本地可用**：`herdr_methods`、`herdr_inspect`、`herdr_call`、`herdr_fs_read`、`herdr_fs_list`、`herdr_fs_grep`、`herdr_fs_image`、`herdr_fs_write`、`herdr_fs_edit`、`herdr_fs_patch`、`herdr_git`、`herdr_exec`、`herdr_exec_start`、`herdr_exec_read`、`herdr_exec_kill`；
- 仅面向旧式终端代理生命周期的 `3` 个工具（`herdr_prompt`、`herdr_since`、`herdr_skill`）会返回 `terminal_runtime_not_configured`；
- **内置 `pty`（macOS/Linux/Windows）**：在 `none` 模式下本机可直接调用，并会出现在裸本机 `herdr_mcp.terminal.list` 结果中（其余不支持平台返回 `pty_unsupported_platform`）；
- **已登记的 `tmux` / `rex` 端点（`RexNone`）**：在 `none` 模式下，显式登记在 `terminals.rex` 与 `terminals.tmux` 的端点保留下方矩阵为各提供者声明的读写动词；其中 `tmux` 写入仍需配置 `terminals.tmux_write_opt_in`。裸 `terminal.list` 与 `terminal.search` 仅向已登记的 `tmux`/`rex` 端点扇出（macOS/Linux/Windows 下 `list` 另含 `pty`），内置 Core/TUI 保持禁用。

**收紧说明（`none_terminal_endpoint_admission`）**：`none` 只表示“没有传统主终端”，绝不打开隐式访问 Core 或 TUI 的口子：

- 保留内置选择器（`backend_instance` 为 `core` 或 `tui`、`target` 以 `core:` 或 `tui:` 开头、`terminal_ref` 以 `core_ref_v1|` 或 `tui_ref_v1|` 开头）在 `none` 下一律返回 `terminal_runtime_not_configured`——即使外部别名占用了保留名 `core` 或 `tui` 也不放行；
- 未指定选择器的裸 `read`/`get`/`run`/`send`/`keys`/`kill`、未登记别名，或已登记端点清单为空时的调用，一律返回 `terminal_runtime_not_configured`（未选择的写调用在读配置前即被拒绝）；
- `herdr_methods` 共用同一准入函数，保证方法目录与真实路由完全一致。

## 提供商中立入口：`herdr_mcp.terminal.*`

五大终端提供者共用 `herdr_mcp.terminal.*` 命名空间下的同一套路由器（本地日常操作也可通过 `hm` CLI 调用，例如 `hm ls`、`hm read`、`hm run`、`hm send`、`hm keys`、`hm attach`、`hm wait`）：

- **只读动词**：`list`、`get`、`read`、`search`、`wait` 与 `events`（跨端点聚合共享 `15` 秒总截止时间，单端点故障降级为部分结果，单目标调用失败关闭；`terminal.get` 只返回单个目标的元数据与代际，不读正文）；
- **写入动词**：`run`、`send`、`keys`、`kill`、`label`（`herdr-core`、`tmux`、`rex` 与 `pty` 支持）、`rm`（`herdr-core` 与 `pty`）、`put`、`exec`（五大提供者均支持）与 `dispatch_agent`（仅 `tui`）。当 `put`、`exec` 或 `dispatch_agent` 传入目标选择器（`target`、`terminal_ref`、`backend_instance` 或 `expected_generation`）时，必须在 `herdr_call` 顶层携带稳定的 `client_request_id`（与 `method` 和 `params` 同级，不可嵌套在 `params` 内），缺失时以 `invalid_params` / `not_delivered` 失败关闭；
- **显式目标前缀**：`core:<address>`、`tui:<w:p>`、`tmux:%<pane>`（或 `tmux:<session>:<window>.<pane>`）、`rex:<session>/<block>` 与 `pty:<id>`；
- **代际绑定引用**：`core_ref_v1|*`、`tui_ref_v1|*`、`tmux_ref_v1|*`、`rex_ref_v1|*`、`pty_ref_v1|*`，在变更前校验端点身份与代际，避免重启或替换窗格后误写入；
- **诚实结果等级**：路由结算（`settle_write_outcome`）严格区分 `delivered`（`ok: true`，已确认执行/写回执）、`accepted`（`ok: false`、`code: "delivery_accepted"`、`delivery_state: "accepted"`、`retryable: false`、`fallback_allowed: false`——后端已受理 RPC 但无法证明完成）与 `unknown` / `not_delivered`（`ok: false`，绝不自动重试）。收到 `accepted` 或 `unknown` 时必须先检查实时状态，不可假定完成或盲目重发；
- **不静默回退与单机作用域**：错误响应保持 `fallback_allowed: false`；非空 `machine` 参数一律以 `cross_machine_unsupported` 拒绝。多机路由在 Cloudflare Edge 层通过 `device_id` 完成（见[多设备群控](existing-worker-connect.md)）。

## 提供者 × 动词能力矩阵

下表直接对应 `crates/herdr-mcp/src/terminal_router.rs` 中的 `TERMINAL_VERB_DESCRIPTORS`（同时驱动 `terminal.list`、`herdr_methods` 与 `herdr_inspect`）：

| 动词 | `herdr-core` (`core:`) | `tui` (`tui:`) | `tmux` (`tmux:`) | `rex` (`rex:`) | `pty` (`pty:`) |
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

在 `terminal.list`、`herdr_methods` 与 `herdr_inspect` 中，`delivery_state_max` 表示写动词的协议上限，而非当前端点可用性；实时可用性请查看 `capabilities`（例如未 opt-in 的 `tmux` 写动词会报 `unavailable`）。

### 各提供者边界与行为细节

- **内置 PTY（`pty`，macOS / Linux Unix PTY 与 Windows ConPTY）**：
  - 在 macOS、Linux 与 Windows 上可用（`pty_terminal::SUPPORTED`）；**其余不支持平台调用 PTY 会以 `pty_unsupported_platform` 失败关闭**。仅限本机回环调用（远端/Edge 调用返回 `local_loopback_required`）。（`put`/`exec` 仍仅限 Unix，非 Unix 返回 `put_unsupported_platform`/`exec_unsupported_platform`。）
  - 进程内有界宿主：最多 `32` 个并发终端、每个保留最多 `2000` 行 / `256 KiB` 历史输出，宿主退出时自动终止子进程；宿主重启会轮换 `ptygen_*`，旧 `pty_ref_v1|*` 引用失效（`stale_target`）。
  - `run` 要求 `backend_instance: "pty"`、`argv`（`1`–`64` 个无 NUL 字符串，总长不超过 `32 KiB`；`managed_shell: true` 时省略 `argv`）与受权 `cwd`，并持久化 `pty_creation_receipt`。写入（`send`、`keys`、`kill`、`label`、`rm`、`put`、`exec`）必须携带代际绑定的 `terminal_ref`；`keys` 中 `Enter` 需 `allow_submit: true`（`submit_key_authorization_required`），`C-c` / `Ctrl+C` 需 `allow_interrupt: true`（`interrupt_key_authorization_required`）。`put` 以 `O_NOFOLLOW` 原子投递到回执私有收件箱；`exec` 仅在校验通过的 `managed_shell=true` shell 内执行有界 `argv`（`shell_busy`/`shell_state_unknown` 先行拒绝）；`dispatch_agent` 不受支持（`agent_identity_unverifiable`）：PTY 子进程是调用方控制的任意代码，没有任何系统事实能证明它是所声明的受支持代理）。
  - `wait`：按 `text`（`1`–`512` 字节，无 NUL）和/或 `state: "exited"` 等待，支持 `timeout_ms`（`0`–`15000`，默认 `1000`）；同时间串行执行一次等待；支持请求取消（`request_cancelled`）；返回 `wait.outcome`（`matched`、`state_reached`、`exited` 或 `checkpoint`），并在快照截断或不完整时标记 `observation_gap: true`（绝不对截断历史误报 `matched`）。
  - `events`：使用统一观测游标 `toc1.<base64url>`（`schema_version: 1`、最大 `2048` 字节、`limit` 为 `1`–`100`、默认 `50`）输出增量事件：`baseline`、`state_changed`、`output_changed`、`label_changed`、`removed` 与 `observation_gap`；跨提供者游标报 `invalid_cursor`，对象或代际不匹配报 `stale_cursor`。
  - `label`：设置或清除（`null` 或 `1`–`128` 字节无控制字符字符串）持久化标签，受创建回执门禁保护（`creation_receipt_missing`），并在 `list`、`get`、`wait`、`events` 中投影。
  - `rm`：仅移除**已退出** PTY 的运行条目与有界历史，校验创建回执并排空读取线程（`2` 秒上限）；对仍在运行的 PTY 以 `terminal_not_finished` 拒绝，绝不隐式 kill。
- **tmux（`3.3` 及以上，写入默认关闭）**：
  - 1.5 起所有写入动作（`run`、`send`、`keys`、`kill`）**默认关闭**。未显式开启时，无论传 `target`、`backend_instance` 还是 `terminal_ref`，一律以 `write_opt_in_required` 拒绝，能力摘要中写动词显示 `unavailable`（`write_opt_in: false`）。
  - 须在 `config.json` 的 `terminals.tmux_write_opt_in` 中按别名显式开启（见下方配置示例，升级注意事项见[运行时升级](runtime-self-upgrade.md)）。
  - 保留既有安全门禁：`-N -S <socket>`、四层 `after-*` hook 检查（`tmux_hooks_present`）、`send`/`keys`/`kill` 创建回执检查（`creation_receipt_missing`），以及 `keys` 的 `allow_submit: true` / `allow_interrupt: true`。
- **Herdr TUI（`tui`）**：
  - `run` 必须传 `backend_instance: "tui"`、非空 `workspace_id` 与非空字符串数组 `argv[]`（否则报 `invalid_params`），在指定工作区创建标签页（`focus: false`）、持久化 `terminal_tui_creation_receipt` 并发送命令文本。
  - **最高结果等级为 `accepted`**：所有 TUI 写入均结算为 `ok: false`、`code: "delivery_accepted"`、`delivery_state: "accepted"`、`retryable: false`、`fallback_allowed: false`（附带 `creation_receipt_op_id`），因为 TUI RPC 无法证明命令已实际执行完。
  - **替换窗格围栏**：`send`、`keys` 与 `kill` 必须用活动创建回执核对全部五项实时身份（`pane_id`、哈希后的 `socket`、`endpoint_generation`、`object_generation` 与 `terminal_id`）。一旦 TUI 重启或替换了窗格（即使复用了同一 `pane_id`），调用一律以 `creation_receipt_missing`（`delivery_state: "not_delivered"`）失败关闭，对替换后的窗格零写入 RPC。
  - 当 `runtime.backend` 设为 `tui` 时，传统 `herdr_prompt`、`herdr_since` 与 `herdr_skill` 继续工作在 TUI workspace/pane 模型上。
- **Herdr App / `herdr-core`（`hc`）**：
  - 支持 `list`/`get`/`read`/`search`，以及全部结算为 `delivered` 的 `run`、`send`（需 `if` 条件）、`keys`（`allow_submit: true` / `allow_interrupt: true`）、`kill`（仅本机回环，需 `client_request_id`）与受管 `rm`；`dispatch_agent` 不受支持（`agent_identity_unverifiable`），因 `herdr-core` 不提供权威实时代理身份。
- **Superlogical Rex（`rex`）**：
  - 通过 Unix socket `/api/control` 上的 `rex.control.v1` WebSocket 连接（兼容 API revision `12`–`24`）。`run` 与 `send` 结算为 `delivered`；`keys` 与 `kill` 结算为 `accepted`（`delivery_accepted`）。`send`、`keys`、`kill` 均要求持久化创建回执（已有或仅带标签的块报 `creation_receipt_missing`）以及显式 `backend_instance`。只读富格式快照（`view.format`，支持 `format: "html" | "vt"` 并显式标记 `plain_text: false`）与截断分页读取（`view.blob_read`）共用同一 `rex_ref_v1` 与 `object_generation`，不改变纯文本 `terminal.read` 行为。

## 登记外部终端与远程准入配置

`tmux` 与 `Rex` 的端点路径不会自动扫描全机，必须显式写入 `~/.config/herdr-mcp/config.json`（仅在需要允许写入时将对应 tmux 别名加入 `tmux_write_opt_in`）：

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

远程与 Edge 调用方准入规则：

- **本机回环调用方**：对 `herdr_mcp.terminal.*` 全部已支持动词开放（含 `pty`）；
- **非回环 / Edge 转发的只读调用**（`terminal.list`、`terminal.get`、`terminal.read`、`terminal.search`）：必须匹配 `terminals.remote_read_allowlist`；该字段默认为空，未配置时一律以 `local_loopback_required` 拒绝；
- **Edge 转发的可写调用**：Core、TUI、Rex 及已 opt-in tmux 上带创建回执门禁的 `terminal.run`、`terminal.send`、`terminal.keys` 可经 Edge 转发调用；`terminal.kill`、`terminal.rm`、`terminal.put`、`terminal.exec`、`terminal.dispatch_agent` 以及全部 `pty` 操作始终仅限本机回环（`local_loopback_required`）；
- **显式 Core 观测路径**：`herdr_mcp.core.status`、`herdr_mcp.core.terminals.list`、`herdr_mcp.core.terminals.get` 与 `herdr_mcp.core.terminals.read` 可由 Edge 调用方免 `remote_read_allowlist` 执行只读观测；
- **`none` 模式准入**：当 `runtime.backend` 为 `none` 时，内置 `pty`（macOS/Linux/Windows）及已显式登记的 `tmux` / `rex` 端点保留各自能力（`tmux` 写入仍需 `tmux_write_opt_in`），而 `core:` / `tui:` 选择器以及裸/未登记调用返回 `terminal_runtime_not_configured`。

## 下一步

- 首次配置独立运行或切换后端：[手动安装](install.md)
- 单进程服务迁移与 1.5 升级说明：[运行时升级](runtime-self-upgrade.md)
- 查看完整配置字段与命令：[CLI 参考](cli-reference.md)
- 了解 1.5 完整协议与支持平台：[平台支持矩阵](platform-support-matrix.md)
- 排查 `terminal_runtime_not_configured`、`write_opt_in_required` 或 `delivery_accepted`：[故障排查](troubleshooting.md)
