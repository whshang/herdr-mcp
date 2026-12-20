# 快速开始

*安装后的第一次真实任务与日常工作习惯。*

> **职责：** 本页从“`herdr-mcp` 已安装并连接”开始，验证第一次真实本地工作链路与日常最佳实践。安装协议见 [Agent 安装](agent-install.md)；人工安装与配置说明见 [手动安装](install.md)。

第一次体验不需要任何终端前提，也不需要先装浏览器扩展。目标是确认 Web AI 能通过公网 MCP 安全到达工作站，在 `workspace_roots` 或已启用的终端渠道里完成可验证的工作。

## 1. 先做一次只读检查

在一个新的 ChatGPT 会话里发送：

```text
用一次只读检查告诉我当前工作站状态、已配置的项目根目录（或可选终端渠道），以及仓库是否有未提交改动。不要修改任何内容。
```

正常路径应当是：

```text
herdr_inspect
  ↓
基于本机事实回答
```

在独立 `none` 模式下，`herdr_inspect` 会展示已验证的 `workspace_roots` 拓扑；通过 `herdr_call` 调 `herdr_mcp.terminal.list` 可列出内置 `pty`（macOS/Linux/Windows）以及已启用的 `herdr-core`、`tui`、已登记 `tmux` 或 `rex` 端点（本机终端操作也可直接使用 `hm ls` / `hm read` / `hm status`）。如果出现 `workstation_offline`、0 tools、OAuth 循环或 `terminal_runtime_not_configured`，先按 [故障排查](troubleshooting.md) 定位对应层。

## 2. 做一次确定性小修改

选择一个安全、容易验证的改动（例如文档错字或小范围配置），要求 Web planner 直接执行：

```text
只读取这次修改需要的 Git 和文件状态，完成一个小修改；在同一安全边界内直接运行相关测试并检查 diff，不要额外调度本地 Agent。
```

推荐工作流：

```text
herdr_inspect → 定向读取 → herdr_fs_patch → herdr_exec + herdr_git diff
```

读文件、看 `git status`、改几行配置和跑单测都不需要再唤醒另一个 Coding Agent；由 Web planner 直接调用确定性工具完成，链路更短，结果更可控。

## 3. 按需使用可选终端渠道或调度本地 Agent

只有当任务需要持久交互终端、独立调查或长时并行实现时，才使用可选终端渠道（见[终端渠道与独立模式](terminal-channels.md)）：

- 使用 `herdr_mcp.terminal.read` / `search` 观察 `core:`、`tui:`、`rex:`、`tmux:` 或 `pty:`，或对支持的渠道发起带回执的 `run` / `send`（注意诚实等级 `delivered` 与 `accepted` 差异，以及 `tmux` 写入需配置 `tmux_write_opt_in`）；
- 仅在启用 `tui` 或 `herdr-core` 运行时时，用 `herdr_prompt` 调度独立本地 Coding Agent；并行开发多个任务时使用独立 Git worktree 隔离工作区。

本地 Agent 的汇报文本不是最终事实来源。Web planner 应始终通过 `herdr_git` 与测试输出重新核验真实状态后再验收。

## 4. 日常工作习惯

- **先观察后改动**：新会话开场先确认当前仓库、分支和工作区状态；
- **mutation 失败先查事实**：遇到超时或中断先重读状态，绝不盲目重复同一写操作；
- **Git 作为结果基准**：代码、diff、测试结果以仓库与实际执行输出为准；
- **需要离开页面时再装扩展**：浏览器扩展负责 Chrome Side Panel 观察、排队下一轮和跨会话接力（见[浏览器扩展](extension.md)与[浏览器控制中心](browser-control-center.md)），日常短任务不依赖它。

## 5. 什么才算第一次体验成功

满足以下条件即表示链路就绪：

1. Web AI 通过 `herdr_inspect` 返回真实本机项目状态；
2. 一次小修改完成验证且能看到真实 `git diff`；
3. 若启用了可选终端渠道，`herdr_mcp.terminal.list` / `read`（或可选 Agent 调度）可准确返回渠道状态；
4. 若启用了浏览器扩展，长任务完成后能安全回到正确会话且不重复执行原 mutation。

深入理解系统与调度原则见[架构](architecture.md)。
