# 总览

herdr-mcp 是一套**独立运行的通用本地开发服务**：它把 **Web AI 的推理与规划能力**接到你自己的开发机，无需绑定任何特定终端即可读写项目文件、操作 Git、运行本地命令，并按需兼容多个现代终端渠道。

> **版本说明：** 当前 Cargo 包版本为 `1.7.0`。

## 它是什么：独立核心 + 可插拔终端渠道

最短的系统模型只有三层：

```text
ChatGPT / Claude / Grok / MCP Client
      │ MCP + OAuth (HTTPS)
      ▼
Cloudflare Edge
      │ authenticated outbound WSS link
      ▼
herdr-mcp（独立本地服务）
      ├─ workspace_roots：文件 / Git / 命令执行（零终端依赖）
      ├─ herdr_mcp.terminal.*：内置 pty（macOS/Linux/Windows）+ 可选 herdr-core (hc) / TUI / Rex / tmux
      └─ 可选浏览器扩展：Control Center / Continuity / WebChat 编排
```

与早期版本不同，**herdr-mcp 不再与 Herdr TUI 绑定**：

- **零终端即可独立使用**：本机不装任何终端运行时时，全新安装自动选用 `runtime.backend` = `none`；配合 `config.json` 的 `workspace_roots`，18 个公共工具中的 15 个直接在本机执行。
- **终端渠道完全可选**：需要实时窗格、交互式终端或本地 Coding Agent 派发时，可直接使用内置 `pty`（macOS/Linux/Windows），或显式选择 Herdr App（`herdr-core` / `hc`）、传统 Herdr TUI、Superlogical Rex 或 tmux（`3.3`+），绝不在不同渠道间静默回退并诚实报告结果等级。日常本地终端操作也可直接使用与 `herdr-mcp` 同包提供的 `hm` CLI（见 [CLI 参考](cli-reference.md)）。
- **多机无入站端口**：工作站主动向你自己的 Cloudflare Worker 发起出站加密 WSS 连接，无需暴露公网端口，用不可变 `device_id` 显式路由多台电脑。

## 一次请求如何流转、事实存放在哪里

1. **规划与调用**：ChatGPT 或本地 MCP 客户端发起一次工具调用（例如 `herdr_inspect`、`herdr_fs_read`、`herdr_exec_start` 或 `herdr_call`）。
2. **公网入口与路由**：Cloudflare Worker 完成 OAuth 校验，根据显式 `device_id` 将请求转发给在线的工作站出站 Link。
3. **本地执行与边界检查**：`herdr-mcp` 校验项目根目录（`workspace_roots` 或已验证的活动工作区）、`HERDR_MCP_READONLY`、macOS TCC broker 与请求幂等账本后执行操作。
4. **终端路由（可选）**：若调用 `herdr_mcp.terminal.*`，路由器按显式前缀（`core:`、`tui:`、`rex:`、`tmux:`、`pty:`）和代际引用精确分发到对应终端渠道。

事实分布清晰且不互相伪造：

| 层次 | 存放的事实 | 说明 |
| --- | --- | --- |
| **代码仓库** | 文件、diff、分支与提交 | 唯一真实的代码状态来源 |
| **herdr-mcp 状态目录** | 设备身份、`config.json`、exec 日志、幂等账本与连续性链 | 位于 `~/.config/herdr-mcp`（及系统凭据库） |
| **可选终端渠道** | 实时窗格输出、PTY 与运行中进程 | 仅在启用对应终端渠道时存在，与聊天会话解耦 |
| **Cloudflare Edge** | OAuth 授权、设备登记表、在线 Link 路由 | 不保存你的本地源码仓库 |

## 谁负责什么

- **Web AI（规划层）**：理解目标、拆解步骤、直接调用确定性文件/Git/命令工具，并在需要独立推理时调度本地 Agent。
- **herdr-mcp（本地服务层）**：提供 `18` 个公共 MCP 工具与 `herdr_mcp.terminal.*` 统一路由、执行安全闸门、管理出站 WSS Link 与多设备配对、以及验签自更新。
- **可选终端渠道（工作现场层）**：详见[终端渠道与独立模式](terminal-channels.md)。
- **浏览器扩展（可选返回回路）**：提供 Chrome Side Panel 控制中心、无 ID 跨会话接力与多平台 WebChat 编排；标准 MCP 本身不依赖它。

深入设计原理与调度边界见[架构](architecture.md)，与同类工具的取舍见[生态对比](herdr-vs-ecosystem.md)。

## 从哪里开始

- **让 Coding Agent 自动安装**：[Agent 安装](agent-install.md)
- **手动安装与独立配置**：[手动安装](install.md)
- **安装后跑第一次真实任务**：[快速开始](quick-start.md)
- **了解独立模式与五大终端渠道**：[终端渠道与独立模式](terminal-channels.md)
- **连接 ChatGPT / 多台电脑**：[ChatGPT Connector](chatgpt-connector.md) · [多设备群控](existing-worker-connect.md)
- **启用浏览器扩展**：[浏览器扩展](extension.md)
- **遇到异常**：[故障排查](troubleshooting.md)
