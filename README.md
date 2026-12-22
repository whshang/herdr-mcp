# herdr-mcp

**简体中文** · [English](README.en.md) · [日本語](README.ja.md)

独立运行的通用本地开发服务：无需绑定单一终端，即可让 ChatGPT、Claude、Grok 等 Web AI 在你自己的电脑上读写文件、使用 Git、运行命令和测试，并按需接入内置 `pty`（macOS/Linux/Windows）、Herdr App（`herdr-core`）、Herdr TUI、Rex、tmux 等现代终端渠道与多机浏览器闭环。

**[文档站](https://whshang.github.io/herdr-mcp/zh-CN/)**

![Herdr-MCP 1.1 系统架构](assets/architecture-zh.svg)

## 一句话安装

把下面一句话发给你电脑上的 Coding Agent：

```text
请按 https://raw.githubusercontent.com/whshang/herdr-mcp/main/docs/i18n/zh-CN/agent-install.md 安装并配置 herdr-mcp；使用最新 Stable GitHub Release，自动完成所有可安全自动执行的步骤，只在 Cloudflare 登录/授权、macOS 完全磁盘访问和 ChatGPT OAuth/Connector 审批需要我操作时暂停。
```

Agent 会检查环境、安装 herdr-mcp、部署 Worker、连接工作站并完成验证。Herdr（TUI）、herdr-core、rex、tmux 都是可选的终端运行时，装不装完全由你自己决定；一个都不装也能独立使用（macOS/Linux/Windows 下内置 `pty` 也可本地工作，仅旧式窗格工具 `herdr_prompt`/`herdr_since`/`herdr_skill` 会返回 `terminal_runtime_not_configured`）。

普通用户不需要 git clone、npm、Cargo、Wrangler，也不需要手动安装 Runtime。

## Cloudflare 配置

- Cloudflare Workers Free 足够使用，不需要绑卡。
- 安装 Agent 会执行 `herdr-mcp worker bootstrap`。
- 没有域名也可以直接使用 `workers.dev`。
- 已有合适域名时，可在 ChatGPT 授权前配置专用 Custom Domain。
- 最终给 ChatGPT 的 MCP 地址必须以 `/mcp` 结尾。

[Cloudflare 配置文档](docs/i18n/zh-CN/cloudflare-edge-deployment.md)

## ChatGPT 配置

1. 在 ChatGPT **设置 → 应用与连接器（Apps & Connectors）**（旧版界面为 **插件 → 浏览插件**）中开启 **Developer mode**。
2. 点击新建 / 添加自定义 MCP Connector，名称建议使用 **`herdr`**。
3. 填入完整 MCP 地址，例如 `https://herdr.example.com/mcp`。
4. 完成 OAuth，并在本机终端用 6 位验证码批准该连接器。
5. 在 ChatGPT Project 中工作。
6. **每个新对话第一次需要通过输入框 `+` 选择或 `@herdr`。**

建议在 ChatGPT Project 的项目指令里写清本地项目文件夹，例如：

```text
本地项目：/Users/you/Documents/my-project
```

安装浏览器扩展后，也可以从 Herdr Control Center 把设备、workspace 和本地文件夹映射同步到 Project 指令。执行前仍以实时 Herdr 状态为准。

[ChatGPT 配置](docs/i18n/zh-CN/chatgpt-connector.md)

## 授权配置

macOS 在需要时授权稳定 broker：

```bash
herdr-mcp permissions status
herdr-mcp permissions setup
herdr-mcp permissions verify
```

只在 `permissions status` 返回 `needs_setup` 时执行 setup，然后在 **系统设置 → 隐私与安全性 → 完全磁盘访问权限** 中授权。固定版本的 broker 可保留已有的文件访问授权；这与 Herdr TUI 的屏幕录制权限分开管理。若 Herdr 更新后无法录屏，参见 [macOS 权限排查](docs/i18n/zh-CN/troubleshooting.md#macos-文件访问与屏幕录制权限)。

ChatGPT OAuth 首次连接时，授权页会给出精确的本地批准命令和 6 位验证码。按页面提示在自己的终端完成批准。不要把 Cloudflare Token、设备凭据或其他秘密发到聊天里。

[安装与授权](docs/i18n/zh-CN/agent-install.md) · [故障排查](docs/i18n/zh-CN/troubleshooting.md)

## 1.1 核心特性清单

- **持久开发现场留在电脑上。** Herdr TUI 的 workspace、终端 PTY、Git worktree、后台服务和长任务不会因为网页对话关闭而消失。
- **一套入口群控多台电脑。** 单个 Cloudflare Worker 可登记多台 macOS / Linux / Windows 工作站，本机保持零公网入站端口，按明确 `device_id` 路由且拒绝盲猜目标机。
- **多账号与连接器强隔离。** 已授权的 Connector、WebChat 账号与浏览器端点独立识别；跨账号与未授权会话严格 fail-closed。
- **确定性工具 + 多 Coding Agent 协同。** 读写、Patch、Git、测试直接走 18 个确定性 MCP 工具；复杂任务可派发给 Codex、Claude Code、Pi、Cline、OpenCode 等任意本机可用 Agent 并持久化异步收箱。
- **多平台 WebChat 编排与接力（1.1）。** 本地 Agent 与扩展协同支持 ChatGPT（参考规划器）、Claude、Grok 会话的创建、续写、中断、归档、排队下一轮与跨会话接力，并支持豆包「AI 创作」生图工作流。
- **浏览器适配器平台与站点 Skill（1.1）。** 提供带 `page_generation` 围栏的受控标签页操作（`browser-page` 的 `observe` / `click` / `fill` / `navigate`）与项目级可复用浏览器技能（`.agents/skills/herdr-browser-<slug>`）。
- **明确交付语义与验签自更新（1.1）。** mutation 明确区分 `applied` / `not_applied` / `uncertain`，绝不在结果不确定时盲目重放；内置基于 GitHub Release Sigstore 证明校验的 `herdr-mcp update` 一键自更新与同 schema 回滚保护。

## 常用方式

### 一个项目

在 ChatGPT Project 指令中保存项目路径。之后可以直接说：

```text
检查这个项目的 Git 状态，修复当前测试失败，只改这个项目，完成后跑相关测试。
```

Herdr 会从实时工作区确认设备、目录和 Git 状态。

### 群控多台电脑

```text
列出我的 Herdr 设备。macbook-main 做后端修改，linux-lab 跑独立测试。使用隔离 worktree，最后合并验证结果。
```

当多个设备都可能执行 mutation 且没有明确目标时，Herdr 会拒绝猜测。

新增电脑时，在已登记设备上运行：

```bash
herdr-mcp worker pair
```

然后在新电脑按返回的 pairing 命令连接。

### 多账号控一台电脑

同一台工作站可以服务多个已授权 ChatGPT / WebChat 账号。每个 Connector、账号和浏览器 session 都保持独立身份。

浏览器控制只会操作 Registry 中已经发现并授权的 session，不会猜账号或跨账号复用会话。

### 本地 Agent 与多平台 WebChat 协作

本地 Coding Agent 也可以通过 `herdr-mcp webchat` 与 `herdr-mcp browser-page` 创建、继续、接力受支持的 WebChat 会话（ChatGPT、Claude、Grok、豆包）或操作受控网页，不需要自己再搭一套脆弱的 Playwright / DOM 自动化。

[本地 Agent ↔ WebChat](docs/i18n/zh-CN/local-agent-webchat-control.md)

## 浏览器扩展（可选）

核心 ChatGPT → MCP → 工作站连接不依赖浏览器扩展。

需要 Chrome 侧边栏 Control Center、Project 绑定、排队下一轮、无 ID 跨会话接力、多平台 WebChat 编排或 `browser-page` 页面适配时，可从商店安装，或用 CLI 直接暂存与当前 Runtime 精确对齐的受管扩展：

```bash
herdr-mcp extension standalone install
```

[Chrome Web Store](https://chromewebstore.google.com/detail/kpcengcaammanfnbclapecdgahdmhanp) · [扩展说明](docs/i18n/zh-CN/extension.md) · [Control Center](docs/i18n/zh-CN/browser-control-center.md) · [浏览器连续工作](docs/i18n/zh-CN/browser-continuity.md)

## 检查状态与日常升级

```bash
herdr-mcp status
herdr-mcp doctor
herdr-mcp link status
herdr-mcp device list
herdr-mcp update
```

`herdr-mcp update` 会自动验证 GitHub Release 签名清单与 Sigstore 构建证明并完成可回滚更新；若提示 Fleet Worker 版本落后，再单独运行 `herdr-mcp worker update` 原地同步 Worker。

按当前已安装版本的升级路径（详见 [v1.7.1](docs/releases/v1.7.1.md) / [v1.6.0](docs/releases/v1.6.0.md) / [v1.4.1](docs/releases/v1.4.1.md) 发布说明）：

- **`v1.5.4` / `v1.6.0` / `v1.7.0` → 最新版（macOS / Linux）**：直接运行 `herdr-mcp update`（自动直达最新正式版）。
- **`v1.4.1`（老分体架构）或 `v1.5.0`–`v1.5.3` → 最新版**：先经过保留的 `v1.6.0` 桥接版本，再自动升级：
  `herdr-mcp update apply --manifest https://github.com/whshang/herdr-mcp/releases/download/v1.6.0/runtime-manifest.json` → `herdr-mcp update apply`
- **`< v1.4.1` 或 Windows**：从 [GitHub Releases](https://github.com/whshang/herdr-mcp/releases/latest) 手工下载最新版本、校验构建证明后安装（Windows 在桌面会话运行 `herdr-mcp.exe service install`）。

macOS Apple Silicon、Linux x86_64 和 Linux ARM64 为 Production。Windows x86_64 / ARM64 当前为 Candidate。WSL 不在支持范围。

[平台支持](docs/i18n/zh-CN/platform-support-matrix.md) · [自更新说明](docs/i18n/zh-CN/runtime-self-upgrade.md) · [CLI 参考](docs/i18n/zh-CN/cli-reference.md) · [完整文档](https://whshang.github.io/herdr-mcp/zh-CN/)

## 常见问题

### 为什么使用 Cloudflare？

ChatGPT 在公网运行，而开发机通常位于 NAT、防火墙、动态网络或公司网络之后。Herdr-MCP 让工作站保持无公网入站端口，由每台设备主动连接到稳定的 Cloudflare 入口。

Cloudflare 同时承担公网 MCP/OAuth 地址、设备路由、重连协调，以及多设备所需的少量共享状态。

### 能不能用端口映射、Tailscale 或其它内网穿透？

其它传输方式只有在同时提供公网 HTTPS MCP 地址、可信 TLS、认证/OAuth、安全设备路由、可靠重连和明确的 mutation 交付语义时，才可以完整替代当前路径。

私网 IP 或仅 Tailscale 可见的地址无法直接被 ChatGPT 云端访问；裸端口映射会扩大暴露面。Cloudflare 是当前公网远程访问正式支持并完成验证的方案。本机客户端已可通过回环 `/mcp` 直连当前主机（`loopback_open`），而 LAN / Tailscale 跨机直连仍在 `#1094` 演进中，尚未成为正式能力；面向 ChatGPT 云端时仍需可访问的公网入口。

### 支持哪些终端渠道？

终端运行时是可选的：`herdr-mcp install` 不下载、不安装、不升级也不启动任何终端运行时。本机没有 `herdr` 时，新配置写入 `runtime.backend` = `none`：仅 `herdr_prompt`、`herdr_since`、`herdr_skill`、保留前缀 `core:`/`tui:` 与未选择目标的调用返回 `terminal_runtime_not_configured`；通过 `workspace_roots` 可直接读写文件/Git/执行命令，macOS/Linux 下内置 `pty`（`pty:`）可直接本地使用，显式登记在 `terminals.rex` / `terminals.tmux` 的端点也保留完整支持能力。

通过统一的 `herdr_mcp.terminal.*` 路由，五个终端提供者（`pty:`、`core:`、`tui:`、`rex:`、`tmux:`）共用同一套动作合同并诚实区分 `delivered` 与 `accepted` 结果等级：

- **内置 `pty`**：macOS 与 Linux 本地回环可用，支持全套 `12` 个动词（含 `wait`、`events`、`label`、`rm` 及统一 `toc1.` 游标）；Windows 报 `pty_unsupported_platform`。
- **Herdr App / `herdr-core`（`hc`）**：支持读写、`run`/`send`/`keys`/`kill`/`rm`（`delivered` 级）。
- **Herdr TUI（`tui:`）**：除传统 `herdr_prompt`/`--machine=<label>` 外，在 `terminal.*` 中支持 `list`/`get`/`read`/`search` 及 `run`（须传 `workspace_id`）/`send`/`keys`/`kill`（最高 `accepted` 级，带五项替换窗格围栏）。
- **Superlogical Rex（`terminals.rex`）**：支持读写、`run`/`send`（`delivered`）与 `keys`/`kill`（`accepted`）。
- **tmux（`terminals.tmux`，`3.3`+）**：写入默认关闭（`write_opt_in_required`），须在 `terminals.tmux_write_opt_in` 按别名显式开启；开启后支持带创建回执的 `run`/`send`/`keys`/`kill`。

详见[终端渠道与独立模式](docs/i18n/zh-CN/terminal-channels.md)和[平台支持矩阵](docs/i18n/zh-CN/platform-support-matrix.md)。

### 窗格类工具返回 `terminal_runtime_not_configured` 怎么办？

这表示当前 `runtime.backend` 为 `none`：herdr-mcp 可以独立运行，WebChat、memory、continuity、Edge/设备、`workspace_roots`、macOS/Linux 内置 `pty` 以及已登记的 `tmux`/`rex` 都照常工作，但没有传统主终端运行时就不会启用 `herdr_prompt`、`herdr_since`、`herdr_skill` 或 `core:`/`tui:`。需要时可自行安装 Herdr TUI 或 Herdr App，把 `runtime.backend` 设为 `tui` 或 `herdr-core` 后重启 runtime。

装好后如果仍异常，先运行：

```bash
herdr-mcp status
herdr-mcp doctor
```

不要因为 shell PATH 暂时找不到 `herdr` 就重复安装第二份 Herdr。按 `doctor` 输出修复路径即可。

### 遇到 `workstation_offline` 怎么办？

它表示 Edge 仍能响应，但目标电脑当时没有有效在线连接。短暂断线会先等待自动重连。

涉及修改操作时，按错误中的 `delivery_state` / retry 信息处理；交付状态不确定的 mutation 不要直接重复。详细见[故障排查](docs/i18n/zh-CN/troubleshooting.md)。

### 必须安装 Chrome 扩展吗？

不需要。核心 ChatGPT → MCP → 工作站连接可以独立使用。需要 Project 绑定、Control Center、浏览器连续工作、排队下一轮、多平台 WebChat 接力或受控页面操作时再安装。

### Herdr-MCP 必须绑定某个 Coding Agent 吗？

不需要。确定性工作可以直接执行，复杂任务可以交给目标电脑上任意兼容且可用的 Agent。

## 相关项目与致谢

Herdr-MCP 从多个开源项目中吸收了成熟思路：

- [Herdr](https://github.com/herdrdev/herdr) — 持久 workspace、终端和 Agent 环境。
- [coding-tools-mcp](https://github.com/xyTom/coding-tools-mcp) — 聚焦确定性 Coding MCP 工具。
- [MCPX](https://github.com/opentokenz/mcpx) — 持久远程 MCP Session 与恢复思路。
- [AgenticGPT](https://github.com/slhaf/AgenticGPT) — Remote Worker 与 managed jobs 架构。
- [codex-with-chatgpt](https://github.com/XiaoDuoYa/codex-with-chatgpt) — Web planner / Codex executor 协作。
- [codex-chatgpt-web](https://github.com/miuuyy/codex-chatgpt-web) — Codex harness + Web 模型推理。
- [OpenAI tunnel-client](https://github.com/openai/tunnel-client) — 安全暴露 MCP 服务给 ChatGPT 的参考实现。

这些项目用于说明来源、启发和生态关系，不表示它们依赖 Herdr-MCP，也不表示其作者对 Herdr-MCP 背书。更多架构取舍见[生态对比](docs/i18n/zh-CN/herdr-vs-ecosystem.md)。

## License

MIT
