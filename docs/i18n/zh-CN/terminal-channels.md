# 终端渠道与独立运行模式

*herdr-mcp 1.5 不绑定任何单一终端：无终端即可独立工作，并可按需接入 Herdr App（`herdr-core`）、Herdr TUI、Rex 或 tmux。*

> **版本说明：** 当前 Cargo 包版本为 `1.4.1`，`1.5` 是 `main` 分支上即将发布的版本。本页说明的技术行为均已在当前 `main` 源码中实现并核对。

## 独立通用服务：`runtime.backend` 与 `workspace_roots`

`herdr-mcp` 可以单独安装和运行，不要求预先安装任何终端软件。配置文件 `~/.config/herdr-mcp/config.json` 中的 `runtime.backend` 接受三个显式值，相互之间绝不静默回退：

| `runtime.backend` 值 | 定位 | 适用场景 |
| --- | --- | --- |
| `none` | **独立通用模式** | 本机不装任何终端，或只使用已登记的 `tmux` / `rex` 只读端点 |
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

边界校验规则：

- `workspace_roots` 必须是非空、绝对路径、无 `..`、已存在的规范目录；
- 禁止配置 `HOME` 根目录及其祖先目录、敏感目录，以及 macOS TCC 受保护目录（`Documents`、`Desktop`、`Downloads`）；
- **15 / 18 个公共工具直接本地可用**：`herdr_methods`、`herdr_inspect`、`herdr_call`、`herdr_fs_read`、`herdr_fs_list`、`herdr_fs_grep`、`herdr_fs_image`、`herdr_fs_write`、`herdr_fs_edit`、`herdr_fs_patch`、`herdr_git`、`herdr_exec`、`herdr_exec_start`、`herdr_exec_read`、`herdr_exec_kill`；
- 仅面向旧式终端代理生命周期的 3 个工具（`herdr_prompt`、`herdr_since`、`herdr_skill`）会返回 `terminal_runtime_not_configured`；
- 即使在 `none` 模式下，如果 `terminals.tmux` 或 `terminals.rex` 登记了本地端点，`herdr_call` 仍支持只读 `herdr_mcp.terminal.list`、`herdr_mcp.terminal.get`、`herdr_mcp.terminal.read` 和 `herdr_mcp.terminal.search`。

## 提供商中立入口：`herdr_mcp.terminal.*`

所有终端渠道共用一套以动词和显式目标前缀为核心的统一路由器，位于 `herdr_mcp.terminal.*` 命名空间：

- **只读动词**：`herdr_mcp.terminal.list`、`herdr_mcp.terminal.get`、`herdr_mcp.terminal.read`、`herdr_mcp.terminal.search`（跨端点聚合共享 `15` 秒总截止时间，单端点故障降级为部分结果，单目标调用失败关闭；`terminal.get` 只返回单个目标的元数据与代际，不读正文）；
- **带回执写入动词**：`herdr_mcp.terminal.run`、`herdr_mcp.terminal.send`、`herdr_mcp.terminal.keys`、`herdr_mcp.terminal.kill`；
- **显式目标前缀**：`core:<address>`、`tui:<w:p>`、`rex:<session>/<block>`、`tmux:%<pane>` 或 `tmux:<session>:<window>.<pane>`；
- **代际绑定引用**：`core_ref_v1|*`、`tui_ref_v1|*`、`rex_ref_v1|*`、`tmux_ref_v1|*`，在写入前验证端点身份与代际，避免重启或重建后误写入旧窗格；
- **不静默回退**：任何错误响应均保持 `fallback_allowed: false`；跨后端不自动降级；
- **单机作用域**：`herdr_mcp.terminal.*` 中的 `machine` 参数当前一律拒绝（`cross_machine_unsupported`）。多台电脑的路由在 Cloudflare Edge 层通过 `device_id` 完成（见[多设备群控](existing-worker-connect.md)）。

## 四大终端渠道能力矩阵

能力取决于目标渠道本身的协议与回执证明。未具备可靠回执的写入动词一律拒绝（`write_refused`），绝不假装等价：

| 终端渠道 | 目标前缀 / 登记方式 | `list` / `get` / `read` / `search` | `run` | `send` | `keys` | `kill` |
| --- | --- | --- | --- | --- | --- | --- |
| **Herdr App / `herdr-core` (`hc`)** | `core:<address>`（内置 Core socket 自动发现） | 支持 | 支持（显式 `argv` 与 `cwd`，写创建回执） | 支持（仅限本 runtime 经 `terminal.run` 创建且带创建回执的终端，否则 `creation_receipt_missing`；且需带 `if` 条件） | 支持（仅限带创建回执的受管终端；提交键需 `allow_submit: true`，中断键需 `allow_interrupt: true`） | 支持（仅限带创建回执的受管终端；仅本机回环，需 `client_request_id`） |
| **Herdr TUI** | `tui:<w:p>`（内置 `herdr.sock`） | 支持 | `write_refused` | `write_refused` | `write_refused` | `write_refused` |
| **Superlogical Rex** | `rex:<session>/<block>`（须在 `terminals.rex` 登记） | 支持 | 支持（按 shell flavor 启动并写创建回执） | 支持（仅限本 runtime 经 `terminal.run` 创建且带创建回执的块，否则 `creation_receipt_missing`；无 `if` 原语，须显式传 `backend_instance`） | `write_refused` | `write_refused` |
| **tmux（`3.3` 及以上）** | `tmux:%<pane>`（须在 `terminals.tmux` 登记） | 支持 | 支持（受管创建并写创建回执，`-N -S <socket>`） | 支持（仅限本 runtime 经 `terminal.run` 创建且带创建回执的窗格，否则 `creation_receipt_missing`） | 支持（仅限本 runtime 经 `terminal.run` 创建且带创建回执的窗格；提交键需 `allow_submit: true`，中断键需 `allow_interrupt: true`） | 支持（仅限本 runtime 经 `terminal.run` 创建且带创建回执的窗格，否则 `creation_receipt_missing`） |

补充说明：

- **Herdr TUI 传统工作流**：当 `runtime.backend` 设为 `tui` 时，`herdr_prompt`、`herdr_since` 与 `herdr_skill` 继续工作在传统 TUI workspace/pane 模型上；而在 `herdr_mcp.terminal.*` 新路由中，TUI 仅开放只读能力。
- **Superlogical Rex 协议与回执边界**：通过 `rex.control.v1` WebSocket 连接 Unix socket `/api/control`（兼容 API revision `12` 至 `24`）。`terminal.send` 实行与 tmux 对称的创建回执门禁：仅允许写入本 runtime 经 `terminal.run` 创建且存在持久化创建回执的块，用户已有块或仅带标签的块一律在连接前以 `creation_receipt_missing` 拒绝（标签绝不授权写入）；同时因 Rex 没有等价的条件 `if` 原语，调用 `terminal.send` 还必须显式传 `backend_instance`。
- **tmux 安全边界**：仅连接已登记的本地 socket，使用 `-N -S <socket>` 确保缺失时不会自动拉起服务，并在执行前检查全局、会话、窗口、窗格四层 `after-*` hook；发现受禁 hook 时以 `tmux_hooks_present` 失败关闭。

## 登记外部终端与远程准入配置

`tmux` 与 `Rex` 的端点路径不会自动扫描全机，必须显式写入 `~/.config/herdr-mcp/config.json`：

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

远程与 Edge 调用方准入规则：

- **本机回环调用方**：对 `herdr_mcp.terminal.*` 全部已支持动词默认放行；
- **非回环 / Edge 转发的只读调用**（`terminal.list`、`terminal.get`、`terminal.read`、`terminal.search`）：必须匹配 `terminals.remote_read_allowlist`；该字段默认为空，未配置时一律以 `local_loopback_required` 拒绝；
- **Edge 转发的可写调用**：允许调用带创建回执门禁的 `terminal.run`、`terminal.send`、`terminal.keys`；`terminal.kill` 始终仅限本机回环调用；
- **显式 Core 观测路径**：`herdr_mcp.core.status`、`herdr_mcp.core.terminals.list`、`herdr_mcp.core.terminals.get` 与 `herdr_mcp.core.terminals.read` 可由 Edge 调用方免 `remote_read_allowlist` 执行只读观测；
- **`none` 模式与写动词**：当 `runtime.backend` 为 `none` 时，`terminal.run`、`terminal.send`、`terminal.keys`、`terminal.kill` 返回 `terminal_runtime_not_configured`，而已登记 `tmux` / `rex` 端点的只读查询仍可正常执行。

## 下一步

- 首次配置独立运行或切换后端：[手动安装](install.md)
- 查看完整配置字段与命令：[CLI 参考](cli-reference.md)
- 了解 1.5 完整协议与支持平台：[平台支持矩阵](platform-support-matrix.md)
- 排查 `terminal_runtime_not_configured` 或 `write_refused`：[故障排查](troubleshooting.md)
