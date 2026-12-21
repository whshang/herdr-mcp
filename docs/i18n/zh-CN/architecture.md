# 架构与设计原则

*让网页模型安全地驱动独立本地服务，并按需接入多个现代终端渠道。*

herdr-mcp 的目标不是“把本机 Shell 直接放到公网上”，而是把**规划、本地确定性执行、可选终端渠道与公网路由**拆成职责清晰的边界：

- **Web AI（规划层）**：拥有完整对话上下文，负责理解目标、拆解步骤、直接执行确定性动作，并只在需要独立推理时调度本地 Agent；
- **Cloudflare Edge（公网入口层）**：提供稳定 HTTPS OAuth / MCP 端点与显式多设备（`device_id`）路由，本机无需暴露入站端口；
- **herdr-mcp（独立本地服务层）**：以 `runtime.backend`（`none` | `herdr-core` | `tui`）运行，在 `none` 模式下凭 `workspace_roots` 直接提供文件、Git 与原生命令执行，同时通过 `herdr_mcp.terminal.*` 统一路由可插拔终端渠道；
- **浏览器扩展（可选返回回路）**：提供 Chrome Side Panel 控制中心、无 ID 跨会话接力与多平台 WebChat 编排；标准 MCP 本身不依赖它。

```text
ChatGPT / Claude / Grok / MCP Client
      │ MCP + OAuth (HTTPS)
      ▼
Cloudflare Edge (OAuth · device_id routing)
      │ authenticated outbound WSS link
      ▼
herdr-mcp 本地服务 (18 个公共工具 · 安全闸门 · 幂等账本)
      ├── workspace_roots: files / Git / native exec (none 模式即完整可用)
      ├── herdr_mcp.terminal.*: 内置 pty:（macOS/Linux/Windows）+ 可选 core: / tui: / rex: / tmux:
      └── Native Messaging (0600 socket) ──► 可选浏览器扩展
```

## 设计原则

1. **规划留在 Web AI**：最强推理模型拥有全部需求与上下文，负责决定下一步看什么、直接做什么、何时委派本地 Agent。
2. **确定性操作直接做**：读文件、`git status`、小补丁与单测由 Web planner 直接调用工具完成，不把每个常规操作都转发给另一个 Agent。
3. **独立核心，终端按需接入**：本机不装任何终端运行时也可正常工作；启用终端渠道时通过显式前缀路由，绝不在渠道之间静默回退。
4. **状态属于真实本地现场，不属于聊天记录**：代码与 diff 留在 Git 仓库，exec 日志与任务账本留在 `~/.config/herdr-mcp`，实时窗格留在用户选定的终端渠道。
5. **失败后先核查事实**：分布式的超时或断链不等于“未执行”；先重观察，再决定是否使用同一幂等键或恢复步骤。
6. **安全来自明确边界**：`workspace_roots` / `managed root` 限定可操作目录、Native Messaging 与公网 OAuth 隔离、mutation 拒绝盲目重放。

## 为什么采用反向出站 Edge

直接把本地 MCP HTTP 端口暴露到公网会把 TLS、固定域名、NAT 穿透与认证维护全部压到每台开发机上。herdr-mcp 让工作站**主动向自己的 Cloudflare Worker 发起出站加密 WSS 连接**：

- Connector URL 与 OAuth `iss` / `aud` 保持稳定，不随家庭或办公网络 IP 漂移；
- ChatGPT 与公网客户端使用 Edge OAuth，不接触本机 loopback bearer；
- 工作站零入站端口；
- 一套 Edge Worker 可通过不可变 `device_id` 明确路由多台已配对电脑；
- 本机 runtime 升级时，公网 Connector URL 保持不变。

## 18 个公共工具与 `herdr_call` 统一扩展面

workstation Runtime Execution Contract 当前为 **epoch 7 / 18 tools**，first-party DEV/PROD 公共 Edge contract 当前为 **epoch 8 / 19 actions**（含 Edge-local `herdr_devices`）；紧邻冻结的 epoch `6` / `5` / `4` / `2` 仅用于有界兼容与回滚，epoch `3` 仅作历史与非 DEV/PROD 基线。

| 类别 | 公共工具 | `none` 独立模式 |
| --- | --- | --- |
| 观测与发现 | `herdr_inspect`、`herdr_methods`、`herdr_call` | 全部可用（`herdr_call` 含 macOS/Linux/Windows 内置 `pty` 与已登记 `tmux`/`rex` 端点） |
| 文件与检索 | `herdr_fs_read`、`herdr_fs_list`、`herdr_fs_grep`、`herdr_fs_image`、`herdr_fs_write`、`herdr_fs_edit`、`herdr_fs_patch` | 凭已校验 `workspace_roots` 全部可用 |
| Git 与命令 | `herdr_git`、`herdr_exec`、`herdr_exec_start`、`herdr_exec_read`、`herdr_exec_kill` | 凭已校验 `workspace_roots` 与原生 `ExecRegistry` 全部可用 |
| 旧式终端 Agent 生命周期 | `herdr_prompt`、`herdr_since`、`herdr_skill` | 返回 `terminal_runtime_not_configured`（需启用 `tui` 或 `herdr-core`） |

长尾方法与多终端渠道统一放在 `herdr_methods` + `herdr_call` 之下，不向模型上下文膨胀几十个独立工具定义：

- **`herdr_mcp.terminal.*`**：跨 `core:`、`tui:`、`rex:`、`tmux:`、`pty:` 的提供商中立路由器（详见[终端渠道与独立模式](terminal-channels.md)）；
- **`herdr_mcp.skill.*`**：按需加载模块化运行指引（workstation control、file search/mutation、Git、exec、agent dispatch、orchestration、self-verification）。

## 直接执行与本地 Agent 调度边界

在启用 `tui` 或 `herdr-core` 等可派发 Agent 的运行时后，应坚持“**能直接做的直接做，值得并行或深度排查时再派人**”：

- **直接做**：单文件阅读、明确的小补丁、查看 `git diff`、运行已知测试命令；
- **调度本地 Agent**：需要跨多文件独立排查、并行调查不同模块、或长时自动修改验证；
- **并行开发隔离**：并行修改代码的本地 worker 应各自使用独立 Git worktree 或独立目录，避免互踩工作区；
- **以真实状态验收**：Agent 返回的文本汇报只是参考，Web planner 应始终以 `herdr_git` 与实际测试输出为准，不把未经确认的超时直接当作失败重发。

## 文件系统与 macOS TCC 安全边界

远程工具不能默认浏览 `$HOME` 全盘目录：

- **独立模式（`none`）**：严格只允许 `config.json` 中通过校验的 `workspace_roots`（绝对路径、无 `..`、已存在规范目录，拒绝 `HOME` 根目录/祖先、敏感路径与 macOS TCC 受保护目录）；其中 Git 仓库开启完整读写与 `herdr_git`，非 Git 目录保持 operational 边界；
- **Git-backed managed root**：启用终端后端且仓库为受管 Git 根时，叠加 `HERDR_MCP_READONLY`、`HERDR_MCP_WRITE_ROOTS`、dirty confirmation 与 busy confirmation 多层闸门；
- **non-Git operational root**：精确匹配且非 `$HOME` 的非 Git 目录允许只读与执行（`herdr_fs_read/list/grep/image` 与 `herdr_exec*`），文件写入对未受 Git 保护的 operational root 一律 fail-closed（`operational_root_mutation_unsupported`）；
- **macOS TCC broker**：受保护目录访问由稳定签名的 `~/.config/herdr-mcp/tcc-broker/herdr-mcp-broker` 承担，仅开放白名单文件/Git 原语；`herdr_exec` 以工作站用户权限运行，**不是 sandbox**。

## 异步任务、幂等与局部退化

长任务采用异步 lifecycle 与持久化 `operations` 账本，而不是阻塞单次 HTTP 请求：

- `herdr_prompt` / `herdr_mcp.agent.task.dispatch` 支持 `idempotency_key`，提交后立即返回稳定 `task_id` 与 Runtime `turn_id`；
- 写操作返回结构化阶段与诚实的 `delivery_state` 等级（`delivered`、`accepted`、`not_delivered`、`unknown`），绝不盲目自动重放；
- 读操作可在控制面偶发抖动时退化为窄范围 list / 直接 Git / 确定性文件读取，做到**读尽量可用、写绝不双跑**。

## 浏览器安全边界与 Runtime A/B

- **浏览器与本地 IPC**：Chrome 扩展通过 Native Messaging 连接本机受限 host，再经仅当前用户可访问的 mode-`0600` Unix socket（`~/.config/herdr-mcp/extension.sock`）通信，网页脚本从不持有本地 bearer；
- **Runtime A/B 与 Edge 解耦**：公网 Edge 地址保持不变，本机二进制通过不可变 generation 与 `runtime/current` 切换，支持 Sigstore 证明校验与同 schema 安全回滚（见[Runtime 自升级](runtime-self-upgrade.md)）。

## 相关阅读

- [终端渠道与独立模式](terminal-channels.md)
- [快速开始](quick-start.md)
- [ChatGPT Connector](chatgpt-connector.md)
- [浏览器连续工作](browser-continuity.md)
- [平台支持矩阵](platform-support-matrix.md)
- [生态对比](herdr-vs-ecosystem.md)
- [故障排查](troubleshooting.md)
