# 多终端后端：同机发现、寻址与有证据的调度

## 状态

- 本文件是**设计参考，不描述已交付能力**。
- 切片 1（tmux 只读）与切片 C（Rex 只读适配器）已分别合入（#1126、#1128）；切片 B+C 统一接线在 #1120 分支：`terminal_router.rs` 把 `herdr_mcp.terminal.{list,read,search}` 统一路由到 `config.terminals.tmux` 与 `config.terminals.rex` 登记端点，聚合 `list`/`search` 跨后端扇出共享 15s 截止、有界并发与部分失败；写/输入动词在任何后端交互前显式拒绝（`write_refused`）；回环准入覆盖整个 `herdr_mcp.terminal.*` 命名空间并先于任何持久化账本查询、预留与回放。跨机路由、写/输入能力与 Edge/relay 放行仍**未交付**，授权粒度（端点/对象级 allowlist、Edge/relay 放行条件与聚合范围）跟踪于 #1122（`v1.4.0`）。
- 初始调研核对基线：本地 `1af9d53f`、`origin/main` `6a71830e`，以及 Heeler `37aede1f1f808e3c88a052e70575a3542d7d9a75`；文末审查结论汇总自 #1121 三轮 codex 对抗审查。后端矩阵区分上游原语与本项目准入，不能作为实机验收结论。

## 目标与非目标

- 在一台电脑上同时发现和使用 Herdr TUI、Herdr App 的 Core、tmux、Rex 等独立端点。同一调用方能按明确目标列举窗格、读取和搜索输出、发文本或键、启动程序、调度 agent、执行有界命令。
- 同一窗格被多个会话引用时，清单保留拓扑关系，执行仍落到同一个真实对象。Herdr 嵌在 tmux 时，两者为不同控制面，不凭相同进程名、标题或 cwd 合并身份。跨后端控制不等于迁移 PTY 或转移正在运行的进程。
- 不修改既有默认后端、工具合同、远端路由、浏览器权限或文件权限；不重写持久任务状态、工作记忆、前端布局、SSH 或 PTY 引擎。首期不自动启动服务、不装 hooks、不修改终端配置、不执行全机扫描、不开放任意后端 RPC。
- “全功能”是分阶段交付的操作集合。缺少可靠前台身份、条件写入或轮次证据的后端，仍可读或手工控制，但不能宣称具有等价的无人值守调度。

## Heeler 的实现证据

下列路径相对 [Heeler 快照](https://github.com/ZingerLittleBee/Heeler/tree/37aede1f1f808e3c88a052e70575a3542d7d9a75)。`README.md` 的支持表和连接方式只列 Herdr TUI、Herdr Core、tmux、Rex；未见 Zellij、WezTerm、kitty、GNU Screen 的适配器。Heeler 是经 SSH 运作的移动控制台，本设计面向同机 Rust runtime，两者的信任与交付合同不同。

| 主题 | 实现与路径证据 |
| --- | --- |
| 机器、端点和抽象 | `Sources/Heeler/Hosts/Host.swift` 固定 `ServerKind`；`HostServerScanner.swift`、`ServerKindDetection.swift` 负责发现；`docs/adr/0047-a-host-is-one-machine-and-lists-its-servers.md`、`docs/adr/0058-a-hosts-servers-share-one-route.md` 区分 Host 路由与后端端点。同一 Host 可挂多个 Server，tmux 每个 socket 单独登记。`Sources/Heeler/Transport/Transport.swift` 是偏 TUI 的强类型协议，另有 `HerdrCore/HerdrCoreTransport.swift`、`Tmux/TmuxTransport.swift`、`Rex/RexTransport.swift` 三份接口，共用部分 Host 服务和控制台投影；没有四者共同实现的全功能 terminal trait。 |
| Herdr TUI | `Sources/Heeler/Transport/HeelerSSHTransport.swift` 对 `herdr.sock` 使用 SSH stream-local 和 JSON API，先 `ping`，以 `session.snapshot`/`agent.list` 和 workspace/pane ID 为主；`pane.read`、`agent.read`、`agent.prompt`、`agent.send_keys`、`pane.send_input` 分开。`EventsSession.swift` 用专门通道订阅、重连后重新取快照；实时终端使用另开的 SSH PTY。Agent 身份和状态来自服务器，prompt 回执只确认交付，不代表完成。针对 alternate-screen，历史不可读时明确返回能力限制。 |
| Herdr Core | `Sources/Heeler/Transport/HerdrCore/HerdrCoreLocator.swift` 定位 Core socket，`HerdrCoreLink.swift`、`HerdrCoreFrame.swift` 处理握手、帧和事件，`HerdrCoreAttach.swift` 分离实时附着与 `terminal.read` 文本输出。`HerdrCoreTransport.swift` 按 terminal address 调 `terminal.get/read/run` 等能力，提交与 `CoreMutationDispatch.swift` 关联；App 布局有独立的 `HerdrAppControl.swift`。`Sources/Heeler/Console/HerdrCoreAgentRule.swift` 用前台程序及 argv 与结构化报告识别，`HerdrCoreTurnState.swift` 管轮次和本地已读。保活重启、首屏与事件先后、只报告 idle 的 agent 与报告 done 的 agent 均需区分。 |
| tmux 探测、身份、启动 | `Sources/Heeler/Transport/Tmux/TmuxProbe.swift`、`TmuxPaths.swift`、`TmuxLaunch.swift` 固定 tmux 可执行文件和现存 socket，区分未安装、版本不兼容、服务器不存在；最低支持 3.3，使用 `-N` 防止探测拉起服务器。`TmuxInventory.swift` 与 `TmuxInventoryLoop.swift` 用 `list-panes -a -F` 轮询结构和前台信息；`$session_id`、`@window_id`、`%pane_id` 分别寻址，linked windows 去重。新程序用 `new-window` 或 `new-session` 的创建回执取 ID。服务器重启前后裸 `%pane_id` 不具备同一性。 |
| tmux 读写与画面 | `Sources/Heeler/Transport/Tmux/TmuxPanePaint.swift` 使用 `capture-pane -p` 的可见屏、历史和 alternate screen 变体；`TmuxPaneAttach.swift` 区分 `send-keys`、`send-keys -l`、十六进制键与命名 paste buffer，必要时 bracketed paste。实时画面采用临时受管 session 链接用户窗口和 control mode；`TmuxControlReader.swift`、`TmuxPaneFeed.swift` 分辨 `%begin/%end/%error`、`%output/%extended-output`、八进制转义、暂停恢复、重绘与窗格移动。慢消费者导致 pause，链接还可能延长窗口寿命；详见 `docs/adr/0045-tmux-hosts-poll-inventory-and-attach-through-control-mode.md`。 |
| tmux agent 状态 | `Sources/Heeler/Console/TmuxAgentRule.swift` 使用前台进程组 argv，缺证据才用 `pane_current_command` 供识别；死窗格或 shell 不当作 agent。`TmuxProgramStatus.swift` 和 `docs/adr/0046-tmux-program-status-comes-from-heelers-integrations.md` 说明 `@heeler-status` 的 `turn`/`blocked` 计数来自受管集成：Claude Code hooks、Pi/Oh My Pi 扩展、部分 agent 的 OSC 7501 由 Helper 通过 `pipe-pane` 读取。无状态集成则未知；不占已有 pipe，校验前台进程组以防嵌套终端误写。缺 hook、刚切前台或权限问答未回报时可能陈旧；Heeler 自己对部分 Stop/Decline 写展示状态，不足以给另一个调度器作为完成凭证。 |
| Rex 探测与寻址 | `Sources/Heeler/Transport/Rex/RexProbe.swift` 探测平台路径和 socket 所有权，不用同名命令推断身份、不启动服务；`RexControlWire.swift`、`RexControlLink.swift` 通过 Unix socket 上的 WebSocket 协商控制协议，Windows 支持通过 `rex __internal dial-stdio --autostart=false` 桥接 named pipe。Heeler 文档列兼容修订 12–24；这是该快照的客户端范围，不是对今后 Rex 的承诺。每端点用 session ID 加 terminal block ID；窗口仅为组织关系，块可能 detached。`docs/guides/rex.md`、`docs/adr/0049-rex-hosts-reach-a-running-rex-server-by-its-socket.md` 有兼容证据。 |
| Rex 读写、事件、状态 | `Sources/Heeler/Transport/Rex/RexInventoryFollower.swift`、`RexInventoryBook.swift` 从 `session.attach_all`、`session.view`、`session.list_blocks` 和 block details 建树，按 seq/revision 避免旧读覆盖新事件；断线事件不补发，即使续连也全量重读。`RexBlockRequests.swift` 有 `format`/`blob_read`、`process`/`program_status`；文本 `write`、paste `block.event` 与其他输入单飞发送并区分已发、未发、未知。实时输出另用 `rex.data.terminal.v1` ticket channel，首屏取服务端重绘，不能把重绘/resize 当纯读操作；见 `RexDataWire.swift`、`RexTerminalPaint.swift` 和 ADR 0050–0052。`Sources/Heeler/Console/RexAgentRule.swift` 核对前台进程与状态报告的归属；`RexTurnState.swift` 明确 Rex 没有原生 turn counter，前台身份与报告时间可用于展示变化，断线跨越的报告不足以证明本次 dispatch 完成。启动能力以 `block_creator.list` 返回的 shell flavor schema 为准；见 `docs/agents/rex-object-operations.md`。 |

**Rex 的身份**：用户指向的 Heeler 明确支持 [Superlogical Rex](https://www.superlogical.com/rex/docs/automate/server-api)，证据有 `RexProbe.swift` 的 `com.superlogical.rex`、`docs/agents/rex-object-operations.md` 的 `com.superlogical.terminal.shell` 及官方链接；本机 Rex skill 也描述相同的 session、tab、pane 和应用控制。当前命令环境找不到 `rex`，未做本机握手；不能把其他同名 CLI 纳入适配。macOS 个人 socket 通常在 `~/Library/Application Support/rex/server.sock`；Linux 有用户运行目录及系统共享 socket。首期仅考虑明示登记的个人端点，共享和 Windows 单独验收。

## 现有 herdr-mcp：可复用与缺口

- [`runtime_adapter.rs`](../../crates/herdr-mcp/src/runtime_adapter.rs)：`RuntimeBackendSelection` 和 `PublicToolRoute` 为进程固定的 TUI/Core 二选一，环境/配置漂移拒绝。`HerdrRuntimeAdapter` 只暴露后端标识、能力和状态摘要，没有 `list/read/send/run` 执行接口；`TuiRuntimeAdapter` 包 `HerdrClient` 并宣告能力，`HerdrCoreClient` 经 Unix peer 校验及 `hello` 取方法集。`public_tool_route_for_selection` 与 `core_public_route` 另有工具准入策略，协议存在某方法不等于公开开放。
- 同一个进程已存在显式 Core 旁路：`herdr_core_explicit_readonly_call` 及显式 send 等逻辑可走指定 Core 方法，`herdr_call` 的 raw forwarding 仍有限制。不要把显式路由扩成任意 raw forwarding，也不要把旧公共工具改成按当前焦点或探测结果自动选择。
- [`prompt.rs`](../../crates/herdr-mcp/src/prompt.rs) 的 `RuntimeTarget` 支持 `tui:<id|name|@role>`、`core:<terminal>`，兼容裸 TUI ID/名称及既有 `core:<machine>/<terminal>`。`canonical_key` 的历史 TUI 形状和任务查找不能就地改写。派发、查状态、收件箱、持久幂等和清扫有各自路径；Core 已有受管派发、终端报告观察和独立 sweeper，`reconcile_core_task_locked` 用 OSC 7501、dispatch 基线和后续轮次推进，未报告走 `report_only`。TUI 路径已有事件序列、围栏和完成证据。新增后端不能塞进现有两个分支的 `else`，也不能用另一套任务库绕过既有幂等和父子关系。
- [`herdr_native.rs`](../../crates/herdr-mcp/src/herdr_native.rs) 本地 `1af9d53f` 只有 CLI 版本、`--machine` 支持和 profile 投影。`7cac9f63` 的同文件新增 `resolve_saved_machine`、`run_remote_herdr_cli`、`remote_agent_list/get/prompt`、`remote_pane_read`，经限定 argv 调 `herdr --machine`，在 `prompt.rs` 追踪远端 `completion_seq` 或 `state_change_seq` 与派发前基线。远端 TUI saved machine 与 Core 机器地址、Edge `device_id` 都是独立命名空间，不复用为通用 SSH 地址。
- [`768-phase2-core-routing.md`](768-phase2-core-routing.md) 保护候选进程隔离、稳定工具目录、同机传输与工具准入分层、Core 原始方法限制、条件目标身份和写入交付语义。按其 2026-11-30 推进记录，Unix Core candidate 已隔离放行；Core 文件原语缺目录与提交绑定，`machine.exec` 缺公共持久执行合同，TUI 同名工具仍拒绝。显式后端能力要保留这些限制。
- 实际缺口是 **请求级端点选择、实例及目标代际、细粒度能力与证据来源、统一收据与观测边界**。只加两个枚举分支或把 `HerdrClient` 套在四个后端外面，都不能解决混合寻址、目标漂移或安全差异。

## 统一接口与路由

保留默认 `runtime.backend` 及旧工具准入。新增一个显式 `herdr_mcp.terminal` 路由，首期只公开窄的 `herdr_mcp.terminal.{list,read,search}` 提案，复用现有调用入口和准入层；具体 MCP 方法名与目录变动待批准。一个小型静态后端分派即可，不预建动态插件系统。后端实例由用户配置的端点别名登记；可只读探测候选，但探测不会自动开通权限。读取型聚合允许逐端点并行、有界返回部分失败；单目标操作只绑定一个端点。

| 原语 | 提议合同 |
| --- | --- |
| `probe` / `list` | 实际端点身份、协议版本、按操作的 `supported/unsupported/unknown`、已授权范围和限制。`list` 带分页/上限，返回对象 ID、父节点、可选别名、后端代际和进程属性；无端点权限时不枚举。 |
| `read` | 指定 `visible` 或 `history`、行/字节上限；结果带 `complete/truncated/unavailable/unknown`、实际覆盖范围和采样标识。默认纯文本，不向下游重放 ANSI/OSC。无法在不切屏、滚动或 resize 的前提下获取历史时明确报降级，禁止偷偷切屏、滚动或 resize。 |
| `search` | 在已授权窗格的有界 `read` 快照上做本地字面查找，返回匹配上下文、快照标识与截断信息。跨后端仅扇出到用户选定范围；无匹配只表示当前覆盖区间。先不建持久索引，也不复用终端接口授予文件、transcript 或全机搜索权限。 |
| `send-keys` | 显式目标、批准的后端无关键枚举、可选修饰键；提交键、中断键单独授权。成功收据仅指后端接收键，不承诺应用消费或下一轮开始。 |
| `send-text` | 仅文字输入，独立于提交，不默认发送 Enter；拒绝控制序列和未获批准的多行提交风险，记录实际送达结果。只有后端能保障目标和输入语义时开放；不能把“发文本”改写成 shell 执行。 |
| `run` | 在明确的宿主和拓扑位置开启受管终端/进程，传递允许的 argv、cwd 和受控环境变量；返回所建对象和所有权凭证。保留人可接手的 PTY；若上游只接受不可安全约束的 shell 字符串，则该配置拒绝。 |
| `exec` | 机器作用域的非交互有界进程，返回退出码、stdout/stderr、截断与超时结果。优先复用现有机器执行策略；在 tmux/kitty 等端点不借 `send-text + Enter`、`run-shell` 或后台 launch 模拟已授权的机器执行。没有等价执行和清理能力时拒绝。 |
| `agent-detect` | 分开报告存在性、kind、前台身份与状态来源；注册、进程指纹、进程名候选的证据等级不同。对未知进程或报告归属不明返回 unknown，绝不把候选升级成可派发。 |
| `wait-status` | 以目标代际、进程身份、dispatch 收据及基线等待明确事件、单调轮次或任务报告；区分 `completed/blocked/failed/timed_out/unknown`。能力缺失时可显式选择等待受管工作者报告；不得等待一段静默后报完成。 |

`run` 创建新对象；后续 `dispatch` 将消息投递到受支持的 agent 并绑定轮次。派发编排仍由现有任务与权限层负责，不能靠原始 `send-keys` 拼装等价合同。设计目标：探测不得自启服务；外部命令使用有界预算；tmux 探测可能触发 hook，准入方式待决（见文末「待决项：tmux `CMD_AFTERHOOK` 执行模型」）；探测数据绑定端点实例、能力版本和有效期，授权按本次调用重新判定。

### 寻址

公共参数分离 `machine`、`backend_instance` 和 `target`。`machine` 省略表示当前已经准入的设备或本地执行域；跨机器由已有授权入口解析 `machine`，Edge 设备路由继续认 `device_id`，禁止按同名猜等同。专属路由仍保留 `core:machine/t7` 的兼容解析，调用同时带两个机器选择器时拒绝。首期 tmux 拒绝任何跨机器选择；以后须目标设备自行登记其 tmux socket。

| 示例 | 解析与执行 |
| --- | --- |
| `tui:w1:p1`、`core:t16` | 旧工具与旧 key 原样。新路线使用目标前缀显式路由，名称和角色仅在支持它们的既有语义中解析。 |
| `tmux:dev:2.1` | 人可读选择器，在已登记且唯一的 tmux 端点内精确匹配 session 名和 window/pane index；不使用 tmux 模糊目标匹配。只用于发现/解析，不直接用于变更。含保留字符的原名不拼字符串，直接使用 `list` 返回的稳定引用。 |
| `tmux:%42` 加 `backend_instance: work` | `list` 返回的 canonical pane ID；如果一个 pane 链接多个 session，保留所有位置，仍只对 `%42` 操作一次。变更还需 `expected_target`。 |
| `rex:<session-id>/<block-id>` | 仅 Rex 本地对象地址，斜线两侧都不是机器。在明确选中的 Rex 实例内解析，窗口标签和可见位置不参与执行。 |

内部解析结果至少绑定 `{machine_identity, backend_kind, endpoint_identity, endpoint_generation, object_id, object_generation_if_known}`。缓存、锁和新式任务/幂等查找用这组身份，不用展示名称。`expected_target` 由 `list` 或受管创建返回，绑定上述元组及准入上下文，不能由调用者自行声明权限。tmux 世代至少以已登记 socket 及 OS 可见的服务实例证据组合判定，单用路径、PID 或 `%42` 都不够；若重启、重连或无法确立端点/对象世代，旧引用不可变更。CLI 前后两次检查只缩小竞态，不能证明输入提交与身份检查原子耦合；后续开放写入前要以测试证实同一后端上下文内的可靠条件写入，对需要检测前台身份的自动派发尤甚。

## 能力矩阵与控制面

下表表示公开上游控制面能提供的候选能力。`原语` 不意味着已被 herdr-mcp 授权；搜索对所有可读后端都是有界快照派生能力。`exec` 均与 pane 输入隔离。

| 后端与控制面 | 列举和读 / 搜索 | 键 / 文本 / run | 状态与 agent | 机器 exec |
| --- | --- | --- | --- | --- |
| Herdr TUI：本地 JSON socket；远端已保存 profile 的 `herdr --machine` | workspace/tab/pane/agent，`pane.read`、`agent.read`；远端 F2 有列表、详情和读原语 | `pane.send_keys/send_input`、agent API、受管 pane/agent 创建；远端 F2 只开放指定读写，非全量 | 本地 agent registry/事件；远端结构化采样及基线，受现有派发策略约束 | 保持既有已准入 `herdr_exec*` 语义；不通过 profile 任意透传 |
| Herdr App：Core framed socket，`hc` 为 CLI；`herdr-app` 管布局 | `terminal.list/get/read`；实际历史是否完整取决于程序和版本，可能带浏览副作用，只开放已验证的 read 模式 | `hc keys/send/run` 对应 Core 原语；发送可能含提交或等待，等价性按探测及现有围栏。当前显式 Core 不等于旧 `herdr_prompt` 开放 | primary `reported/status/turn` 或 task report；结构化前台不是 TUI agent registry | 原生 `machine.exec` 存在；现有公共等价路由继续拒绝 |
| [tmux](https://man.openbsd.org/tmux)：`tmux -N -S <socket>` / control mode | `list-panes -a -F`，`capture-pane -p`；alternate screen、history limit 和折行影响覆盖范围 | `send-keys`、字面文本 `-l` 或具名 buffer paste；`new-window/split-window` 等可启动程序，有界 argv 与所有权须验证 | `pane_dead`/退出码仅是进程证据；前台候选不代表 agent 就绪。结构化 hooks/OSC 另需可信集成， control mode 事件不等于 agent turn | `run-shell`/`wait-for` 不给本项目所需 exec 结果与所有权；不开放 |
| [Superlogical Rex](https://www.superlogical.com/rex/docs/automate/server-api)：个人 socket 上 WebSocket；Windows named pipe / stdio 桥 | session/window/block 与 `format`/blob capture；按修订协商 | `block.event`/write，依 flavor schema 创建 shell/argv；先核对 mutation 回执、前台和命令 schema | `process`、`program_status` 和事件；无可信轮次则只观察或绑定工作者报告 | 无已验证等价机器 exec；保留拒绝 |
| [Zellij](https://zellij.dev/documentation/cli-actions.html)：`zellij --session <name> action …` 与本地 server IPC | 当前文档列 `list-panes`、`list-tabs`、`dump-screen`、`watch-pane`；老版本、精确 pane 参数、文件输出与 stdout 支持需探测 | `write`/`write-chars`/`paste`、`new-pane` 等；只接接受显式目标的版本与 action，不借 `focus-pane-id` 后再写 | pane ID、进程与布局不是完成事件；插件方案另立项 | 拒绝 |
| [WezTerm](https://wezterm.org/cli/cli/index.html)：`wezterm cli`，Unix mux/GUI 端点或已配置 mux domain | `list --format json`、`get-text --pane-id`；端点与 numeric pane ID 必须同时固定 | `send-text --pane-id`、`spawn`/`split-pane`；专用键语义未核实，不用字节串冒充可靠按键接口 | 无已核实的跨应用结构化 agent 轮次 | 拒绝 |
| [kitty](https://sw.kovidgoyal.net/kitty/remote-control/)：`kitten @ --to unix:…`，远控也可经 TTY；仅考虑已授权 Unix socket | `ls` JSON 与 `get-text --match id:…`；准确 window ID，权限按 action | `send-key`、`send-text`、`launch` 原语随版本探测；依 `allow_remote_control`、`listen_on`、密码/访问规则。不得为接通而打开广域远控 | 前台进程元数据可作识别候选，不证明轮次结束 | 拒绝 |
| [GNU Screen](https://www.gnu.org/software/screen/manual/screen.html)：`screen -ls` / `screen -S <session> -p <window> -Q/-X …`，每用户 socket | `windows` 查询能力随版本；常见读法 `hardcopy -h` 写文件，不能当纯 stdout 读取；window 与 display region 不等价 | `stuff` 注入字符、`screen`/`exec` 等原语；准确窗格身份、确认与临时文件权限差，默认不做变更 | 无已证实的通用 agent 状态；版本可观测性弱 | 拒绝 |

## 完成、权限与失败模型

1. **证据层级**：只使用同端点、同目标世代、同前台或受管进程身份，并可关联本次 dispatch 的可信报告。优先后端原生序列/轮次或带 task ID 的工作者报告；保留 TUI、Core 已有判定，统一返回证据来源。`run` 的退出码只证明所启动进程退出，不替其他 agent 轮次结案。前台程序识别只供发现候选；进程列表、渲染文本、spinner、提示符、屏幕不变、模型语义分类均不得授权 send、判定完成或触发后续动作。屏幕可供人定位问题，不能自动回答批准对话框。
2. **事件缺口**：按实例/目标/进程/轮次基线合并，重复和过期观察不会改写终态；断线、缺事件或复用对象触发重新采样。只有新快照仍能证明同一轮次才可恢复；Rex 只拿到新版 `done`/时间戳或 tmux 只看到前台换成 shell 时仍为 `unknown`。无可信状态时允许查输出、继续等待工作者结构化报告或手工结束；未收到报告就超时或保留未知，不能发完成通知或自动回收。
3. **授权**：分别授权发现/读取、文字、按键、提交/中断、启动、执行和清理，权限绑定调用方、机器、端点与真实对象。首期默认只读且显式登记，后续先支持 runtime 自建对象，现有用户 pane 仅在显式认领与单独授权后进入写路径。受管身份不是进程名或可随意写入的 pane option；本机同 UID 不构成对恶意进程的防伪边界。禁止自动确认、强行夺焦点、清用户草稿或覆盖现有 pipe/hook。
4. **输入和资源**：固定绝对可执行文件及受信 socket，拒绝请求传任意命令模板、路径或环境覆盖；用 argv、固定格式与有限参数，拒绝 NUL/控制字符和目标选择歧义。清理只针对本次取得所有权的对象。输出有界和归一化，默认不记录内容、命令秘密或原始输入，不向未获授权入口暴露 socket 路径和历史。审计保留调用方、对象、操作、能力、时间、交付与证据结果。终端内容和搜索命中是数据，不能成为放宽权限的指令。
5. **交付**：复用既有持久化预留和幂等规则。发出前确切拒绝为 `not_delivered`，得到后端正向确认可报 `delivered`，发出后回执丢失、进程超时或部分粘贴为 `unknown`；`delivered` 不等于程序消费、agent 接受或完成。多段操作分别记阶段，禁止把“文字已发、提交未知”合并为未发送。只在强证据确认未应用且原准入仍有效时允许明确重试；永远 `fallback_allowed:false`，不得改走另一个端点、机器、transport、焦点窗格或 shell。只读采样可按预算退避，上一轮落定后才调度下一轮。

## 分阶段切片与验收

1. **tmux 只读首片**（#1121，未合入，移 `v1.4.0`）：同一个运行中的服务兼容旧 Herdr 路由，同时从已登记的 tmux Unix socket 提供 `list/read/search`。用 `-N -S`、固定格式、严格解析和 bounded `capture-pane`，先单次 CLI，不安装或修改 hooks/配置、无 control mode 或助手进程；tmux `after-*` hook 的执行模型见文末待决项。测试使用两个独立隔离临时 socket，覆盖 `%pane_id` 撞号、linked window、重命名/重启、alternate/history 截断、socket 缺失时不拉起服务，并验旧 TUI/Core 合同。只读结果与授权范围和快照覆盖显式一致。
2. **只在受管对象开写**：先验证固定端点的身份围栏、argv/cwd、带回执的 `run` 与受限文本/键；验收并发变更、目标替换、特殊字符、失联、重复幂等键、未知交付不重发、回收不触及同 socket 的用户 pane。验证没有可靠前台耦合时，保留对现有 pane 的自动派发拒绝。只读回滚不升级现有服务和任务数据。
3. **受控 dispatch 与完成**：先用现有任务报告合同接入一个受管 agent，证明端到端并发轮次与阻塞；同时用 TUI/Core 回归现有完成和通知。仅当 hooks/OSC 桥可按用户授权安装且有隔离和可靠归属证据后，增加原生 `wait-status`；已存在的 `pipe-pane` 只报冲突。没有结构化证明就保持 `report_only`，不读屏填状态。实机验收包含同机跨三后端派发、并行运行及故障不回退。
4. **Rex 及后续后端**：先做本机目标修订探针和只读 capture，将断线、重启、block 身份变化跑完；写入按上一片的独立门槛。Zellij、WezTerm、kitty 依据真实版本和明确 socket/目标测试决定接入顺序；Screen 不先承诺写。需要实时视图再考虑 tmux control mode、Rex data channel。远端非 TUI、跨机发现、广域 exec 与布局变更另行立项，不自动继承权限。

退出条件：授权面需要放宽、无法证明目标身份或交付、需要破坏已有公共和持久合同、需要安装或迁移生产服务时，停止该能力并交独立决策。后续验证用隔离运行实例与专用 socket，不改 `runtime/current`。只读切片回滚通过禁用新增端点/方法，保留旧路由；计划中的写切片要验证关闭功能不会重放不确定操作或回收用户对象。

## 取舍与决策

| 借鉴 | 不照搬 |
| --- | --- |
| 一个机器多个显式后端端点；实例和真实对象独立寻址，重连重新验证。 | SSH 路由竞速、自动配对、发布助手和移动端布局没有必要；同机 terminal route 复用现有 runtime 准入。 |
| tmux 稳定 ID、版本/端点探测、防自启、文本和按键分离；Rex 协商、事件顺序、单飞输入和读写收据。 | 为读屏创建 attach session、链接用户窗口或操作可见尺寸；首期快照足够，避免无形延长窗口寿命或影响焦点。 |
| 前台进程身份和结构化状态分离，缺报告显示未知，采用受控 integrations 时核对进程归属。 | 不消费 `@heeler-status` 作为授权或完成权威，不复刻基于屏幕和客户端已读的展示推断，不在发送 Stop/Decline 后补写完成。 |

待批准两项：一是新增显式 terminal 命名空间并保持旧工具合同，不把所有旧工具改成多后端；二是首期只读、仅用户登记本地端点，后续写先限自建对象，是否允许认领既有用户窗格另行决定。首个实现切片采用 tmux；Rex 已确认产品身份，仍需选定验收版本和环境。

## 切片 1 审查结论与待决项（来自 #1121 三轮对抗审查）

### #1121 未合入审阅快照（非已交付行为）

- **`argv` 与格式串纪律**：外部输入（端点别名、人类可读选择器、搜索词）不拼入 tmux 格式串或命令模板；传入 `tmux` argv 的外部数据仅限配置登记的绝对 socket 路径（`-S`）、严格 `%<数字>`（`-t`）和有界行数（`-S -<N>`）；格式串仅用常量模板（含内部随机 nonce）与 `\x1f` 分隔，杜绝 `#()` 注入路径。
- **随机 nonce 帧标记**：单连接 `display-message PRE ; capture-pane ; display-message POST` 采用 `getrandom` 生成的 128-bit 随机小写 hex nonce；解析仅检验首尾行并核对 9 字段 `\x1f` 结构与服务端/窗格身份，stdout 截断时完全不采信 `POST`，防止普通 pane 正文伪造完整标记。
- **漂移与截断语义**：单次抓屏完整度仅依据该次调用内的实时 `PRE`/`POST` 标记，不沿用先前 `list-panes` 快照；漂移比较覆盖 `alternate_on`、`history_size`、`history_limit`、`pane_height` 四项；状态判定严格遵循以下优先级：`unavailable`（`history` 模式下处于或切入 alternate screen）→ `truncated`（stdout/行/字节截断（含 stdout 截断导致的缺 `POST`）或仅 `history` 模式下 `history_limit > 0` 且 `history_size >= history_limit`）→ `unknown`（四项元数据漂移）→ `complete`；无截断时缺少或损坏 `POST` 标记直接按解析失败拒绝，不泛称为 `unknown`。
- **配置兼容与手动降级**：`config.json` 顶层保持 `deny_unknown_fields` 严格校验（避免拼写错误静默回退到默认后端或静默丢弃端点），空 `terminals` 时省略序列化；若写入非空 `terminals.tmux` 后需降级至 `v1.3.0` 及更早版本，必须先手动删除 `config.json` 中的 `terminals` 段。
- **准入模型**：仅 `config.json` 显式登记的本地端点可读（不自动发现、不读默认 socket），面向本机回环调用方（含免 bearer 的回环 `/mcp` 与本地 Unix IPC CLI）开放；在 #1121 审阅快照中，非回环与 Edge/relay 调用方在普通 relay handler 被拒绝（`local_loopback_required`），但同范围匹配 `client_request_id` 键可先重放已结算成功摘要（不含窗格正文、不执行 tmux）；该顺序缺陷已在 #1121 分支修法——准入判断前移到任何持久化账本查询、预留、重放与工具执行之前，因此经 Edge/relay 转发且持有同键的调用方只得到 `local_loopback_required`，拿不到已结算摘要。更细粒度的端点/对象 allowlist、Edge/relay 放行条件与聚合范围跟踪于 #1122（`v1.4.0`）。

### 待决项：tmux `CMD_AFTERHOOK` 执行模型

- **上游源码与静态审查事实**：上游 tmux 3.6b（`cmd-queue.c`）在执行带 `CMD_AFTERHOOK` 标记的命令（包含 `display-message`、`list-panes`、`capture-pane`、`list-sessions`、`list-windows`、`show-options`/`show-hooks`）时，按命令目标或当前上下文选会话，有配置且未屏蔽时可触发对应的 `after-*` hook。探测命令自身（如 `display-message`、`list-sessions`）会在会话级检查完成前就先触发当前会话的 `after-*` hook，且检查与抓屏之间亦存在 hook 变更窗口；因此**「先检查再拒绝」做不到严密**。
- **两个候选模型（待拍板）**：
  1. **只准入受管隔离端点**：仅允许接入由 runtime 创建或独立隔离配置的 tmux socket/实例，不直接接入用户任意既有 tmux 会话。代价：失去直接观测用户已有 tmux 会话的能力，并引入受管实例生命周期管理成本；收益：可将自定义 hook 触发面收敛在受管实例内。
  2. **登记即确认为信任边界**：将用户显式登记本地 socket 视为确认接受该 socket 既有配置与 hook 行为，不再以 `show-hooks` 探针冒充纯读保证。代价：无法在协议层阻止已登记会话的 `after-*` hook 执行；收益：实现简单，可直接只读观测用户既有 tmux 会话。
- **切片 1 取用模型 2**：显式登记即视为用户接受该 socket 的 hook 配置；`show-hooks` 四层探测（全局/会话/窗口/窗格）只作为尽力而为的拒绝条件，命中即 `tmux_hooks_present`，读不到、超限或出现无法解析的行即 `tmux_hook_check_failed`。窗口层必须查两次：tmux 按 hook 名自定作用域，`set-hook -w` 写入 `after-capture-pane` 这类会话级 hook 时落在会话表，只有按目标解析的 `show-hooks -t <window>` 能看到，而真正窗口级 hook（如 `pane-mode-changed`）只出现在显式窗口表 `show-hooks -w -t <window>`；窗格层使用 `show-hooks -p -t <pane>` 读显式窗格表，因为 `pane-died` 这类窗格级 hook 既不在窗口表也不在按目标解析的会话视图中。代码与文档均不声明读取命令「无副作用」：全局层探测本身是一条入队命令，会话级 `after-list-sessions`、`after-display-message` 只有在枚举会话或投递消息之后才可观察，所以在不可信服务器上这类 hook 可能在端点被拒绝之前已执行过一次。模型 1（只准入受管隔离端点）保留为后续加强选项。

### 切片 1 分支上的实装约束（#1121，未合入）

- **hook 输出失败关闭**：`show-hooks` 每行按「空行 / 裸 hook 名（未配置）/ `名称[序号] 命令` 已配置」分类；无法识别的非空行按 `tmux_hook_check_failed` 拒绝端点，不把解析失败当作「未配置 hook」。
- **标记行严格 UTF-8**：`PRE`/`POST` 标记行按严格 UTF-8 解码，非法字节按 `parse_error` 拒绝；只有标记之间的终端正文按有损解码，因为终端输出本身就是任意字节。
- **超时语义统一**：单命令超时 `tmux_timeout` 只置 `incomplete: true`，仅整体 15 s 截止 `deadline_exceeded` 置 `deadline_exceeded: true`；聚合 `list`/`search` 的单端点失败与单目标响应使用同一判定。
