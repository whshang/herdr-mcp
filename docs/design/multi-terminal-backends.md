# 多终端后端：同机发现、寻址与有证据的调度

## 状态

- 本文件是**设计参考，不描述已交付能力**。
- 切片 1（tmux 只读）与切片 C（Rex 只读适配器）已分别合入（#1126、#1128），切片 B+C 统一接线已合入（#1130），tmux 格式串分隔符修正已合入（#1137）；#1121 未合并即关闭，由上述 PR 取代。现状：`terminal_router.rs` 把 `herdr_mcp.terminal.{list,read,search}` 统一路由到 `config.terminals.tmux` 与 `config.terminals.rex` 登记端点，聚合 `list`/`search` 跨后端扇出共享 15s 截止、有界并发与部分失败；写/输入动词在任何后端交互前显式拒绝（`write_refused`）；回环准入覆盖整个 `herdr_mcp.terminal.*` 命名空间并先于任何持久化账本查询、预留与回放。跨机路由、写/输入能力、Herdr TUI 与 Core 后端接入以及 Edge/relay 放行仍**未交付**，授权粒度（端点/对象级 allowlist、Edge/relay 放行条件与聚合范围）跟踪于 #1122（`v1.4.0`）。
- 初始调研核对基线：本地 `1af9d53f`、`origin/main` `6a71830e`，以及 Heeler `37aede1f1f808e3c88a052e70575a3542d7d9a75`；文末审查结论汇总自 #1121 三轮 codex 对抗审查。1.5 统一寻址方案（下文「1.5：以 `terminal.*` 为唯一寻址面」）核对基线 `ab5a4e64`、hc 0.1.23 与 Herdr TUI 0.9.5。后端矩阵区分上游原语与本项目准入，不能作为实机验收结论。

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

以下四项是 1.4 的历史切片范围；1.5 的切片以下文「1.5：以 `terminal.*` 为唯一寻址面」中的 B2–B8 为准。

1. **tmux 只读首片**（已交付：#1126，统一接线 #1130；#1121 未合并即关闭）：同一个运行中的服务兼容旧 Herdr 路由，同时从已登记的 tmux Unix socket 提供 `list/read/search`。用 `-N -S`、固定格式、严格解析和 bounded `capture-pane`，先单次 CLI，不安装或修改 hooks/配置、无 control mode 或助手进程；tmux `after-*` hook 的执行模型见文末待决项。测试使用两个独立隔离临时 socket，覆盖 `%pane_id` 撞号、linked window、重命名/重启、alternate/history 截断、socket 缺失时不拉起服务，并验旧 TUI/Core 合同。只读结果与授权范围和快照覆盖显式一致。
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

已于 #1120 批准的两项：一是新增显式 terminal 命名空间并保持旧工具合同，不把所有旧工具改成多后端；二是首期只读、仅用户登记本地端点，后续写先限自建对象，是否允许认领既有用户窗格另行决定。首个实现切片采用 tmux；Rex 已确认产品身份，仍需选定验收版本和环境。（1.5 中已由 G1/G3/G4/G6 扩大范围并定下选型，见下文「已定决策」。）

## 1.5：以 `terminal.*` 为唯一寻址面

### 决策与边界

- 用户决策（2026-12-04，原话）：「A 更通用一些，支持rex及其他终端渠道」；写路径顺序「Core（hc）先，Rex 次之，tmux 作为后续兜底」。据此，`herdr_mcp.terminal.*`（`terminal_router.rs` 的请求级路由）成为唯一的终端寻址模型；Herdr Core、Herdr TUI、Rex、tmux 及以后的终端都是它的后端；旧 `tui:`/`core:` 目标保留为兼容解析。
- 本节是设计，不描述已交付能力。不改 18 个公共工具、不改进程级 `runtime.backend` 的默认值与语义、不改写已存储的任务键。herdr-mcp 自身在 Core 下执行文件与命令的方案见 [`768-phase2-core-routing.md`](768-phase2-core-routing.md)（C0 并行补充），本节只引用、不重复。
- 上文两项已在 #1120 批准：显式 terminal 命名空间保持旧工具合同；首期只读、写入先限 runtime 自建对象。认领既有用户窗格已由决策 G3 决定：B4 实测前不开放。
- **范围变更**：#1120 原批准范围是「仅用户登记的本地端点」。2026-12-04 主人决定把 Core、TUI 统一到 `terminal.*`，主 Agent 据此定下 G1 与 G6，内置 Core/TUI 端点无需登记即可被 `list` 发现。这扩大了 #1120 的范围，实现切片须在 PR 中写明这一点。

### 目标模型：一个路由器，多个后端

- 路由器仍是 `terminal_router.rs`。今天 `enum Backend { Tmux, Rex }` 与 `select_endpoints`/`discriminate_single_route` 只认 `config.terminals.{tmux,rex}`；目标形态把后端扩成 `{Core, Tui, Rex, Tmux}`，后续终端按同一形状加枚举分支。继续用静态分派，不建插件系统。
- 现有不变量全部保留：`machine` 非空即 `cross_machine_unsupported`（`reject_cross_machine`）；聚合 `list`/`search` 共享 15s 截止（`TERMINAL_OVERALL_DEADLINE`），单端点失败降级为部分结果；单目标冲突提示一律 `invalid_target`，不回退；整个 `herdr_mcp.terminal.*` 命名空间先过回环准入（`mcp.rs` `terminal_local_loopback_refusal`，在账本查询与重放之前，分派处再判一次）；读写动词以外一律 `write_refused`（`terminal_write_refusal`）。
- 每个后端产出同一组身份字段 `{backend_kind, endpoint_identity, endpoint_generation, object_id, object_generation}`，以及 6 段不透明引用 `<kind>_ref_v1|alias|endpoint_identity|endpoint_generation|…`，形状与现有 `tmux_ref_v1`（`tmux_terminal.rs` `terminal_ref`）、`rex_ref_v1`（`rex_terminal.rs` `terminal_ref_for`）一致。`discriminate_single_route` 的投票源随之增加 `core:`/`tui:` 前缀、`core_ref_v1|`/`tui_ref_v1|` 和 `coregen_`/`tuigen_` 代际前缀。

| 后端 | `endpoint_identity` | `endpoint_generation` | 对象地址与 `object_generation` | 证据 |
| --- | --- | --- | --- | --- |
| Core | `core.id`：hello `CoreInfo.id`，schema 写明 “Permanent random id, reset only when state is wiped”；本机探针值 32 位 hex，与 `~/.local/state/herdr-core/default/core.json` 的 `id` 键同源 | 监听者指纹 `unix:<pid>:<dev>:<ino>:<core_id>`，即现有 `HerdrCoreClient::advisory_target_ref` 与 `expected_core_target` 的格式；同 UID 进程可替换，只作提示性围栏 | 地址 `t7` 或 `<machine>/t7`。schema：`address` “this terminal forever on this core”；`machine/t7` 的机器由 Core 自己转发，`Machine.id` 是对端 Core 的永久 id。对象代际取 `core_id:address:created_ms`（`created_ms` 为 `Terminal` 必填字段） | `rpc.discover` 与 `hello` 只读探针（hc 0.1.23） |
| Herdr TUI | 已解析 socket 路径的哈希，与 `tmux_ep_*`/`rex_ep_*` 同法 | 服务端 peer PID、socket `dev`/`ino` 组合；`ping` 只返回 `version 0.9.5`、`protocol 22` 与 `capabilities`，**没有实例 id** | 窗格 `w1:p1`，只在一个 Herdr server/session 内有效（`AGENTS.md` Herdr 0.9.1 第 7 条）；agent 名与 `@role` 只是派发选择器，不当身份 | `herdr.sock` 只读 `ping` 探针；`paths.rs` socket 解析 |
| Rex | `rex_ep_*`（已交付） | `rexgen_{instance_id}_{started_at}_{dev}_{ino}`（`endpoint_generation_string`） | `rex:<session>/<block>`；代际为端点代际加两段 id（`object_generation_string`） | `rex_terminal.rs` |
| tmux | `tmux_ep_*`（已交付） | `tmuxgen_{server_pid}_{start_time}_{dev}_{ino}`（`tmux_terminal.rs`） | `tmux:%N`；`%N` 服务器重启后不保证同一性 | `tmux_terminal.rs` |

- **更正**：hello 的 `generation` 是**协议代际**，不是实例代际。探针返回 `generation: 1`，herdr-mcp 把它投影为 `protocol_generation`（`herdr_core_explicit_readonly_call` 各分支），发起方也以同名字段声明自己支持的协议（`HERDR_CORE_PROTOCOL_GENERATION`）。因此 Core 实例重启、socket 重建后 `generation` 不变，不能用来判定目标漂移；实例变化只能从监听者指纹看出。`TASKS.md` B2 写的「bound to `core.id` + `generation`」应读作「`core.id` + 监听者指纹 + 地址」。
- Core 的地址永久不复用，所以对象身份 `core.id + address` 可跨 Core 重启保持（`keep` 恢复的终端仍是原地址）；端点代际变化时只让旧的 `core_ref_v1` 失效于**写**，读可以重新解析。TUI 没有实例 id，端点代际只能退化为 socket 指纹加 peer PID，和 tmux 一样「无法确立代际就不可变更」。

### 旧目标的映射与存量兼容

| 旧写法（`RuntimeTarget::parse`） | `terminal.*` 目标 | 说明 |
| --- | --- | --- |
| `tui:w1:p1`（显式） | `tui:w1:p1` | 同一字符串，后端 `tui`。 |
| 裸 `w1:p1` | 不接受，须写 `tui:w1:p1` | `discriminate_single_route` 现已拒绝无前缀目标；裸 ID 只在派发与任务查询里沿用旧解析。 |
| `tui:<agent>`、`tui:@role`、裸名、裸 `@role` | 不接受 | 名称和角色不是身份，只在 `herdr_mcp.agent.task.*` 等既有语义里解析（上文「寻址」表）。 |
| `core:t7` | `core:t7` | 后端 `core`，端点为当前进程解析出的 Core socket。 |
| `core:<machine>/t7` | `core:<machine>/t7` | `<machine>` 是 Core 侧机器名，不是 herdr-mcp 的 `machine` 或 Edge `device_id`；请求同时带 `machine` 时按现有规则拒绝。 |
| `tmux:…`、`rex:…` | 原样 | 已交付。 |

- `canonical_key` 不改：TUI 仍是裸 id，Core 仍是 `core:<terminal>`（`prompt.rs` `RuntimeTarget::canonical_key`）。按幂等键查任务时（`prompt.rs` `task_status_by_idempotency`）：先用 `stable_digest(herdr_prompt/task_key, idempotency_key)` 的摘要取候选任务；多于一条直接返回 `agent_task_lookup_ambiguous`，没有则 `agent_task_not_found`；只有唯一候选才对账，然后要求摘要一致、`task.target` 或 `task.requested_target` 等于请求目标的 `canonical_key`、`parent_session_ref` 与调用方一致，三者缺一即 `agent_task_not_found`。所以键和目标相同但父会话不同也不命中，这是会话隔离，迁移必须保留。`parent_target`、`agent.task.ack` 范围同样先过 `RuntimeTarget::parse(...).canonical_key()`。**不就地改写存量键**，也不加双写；存量记录继续按同一套摘要、歧义与父会话规则查找，新入口不得绕过这三步。
- 已知缺口：Core 任务键 `core:t7` 不含 `core.id`，schema 只保证地址在同一 `core.id` 下不复用；Core 状态被清空后 `core.id` 重置，新 Core 是否重新从 `t1` 编号未经验证，若复用，旧任务会对上新终端（`reconcile_core_task_locked` 只按地址 `terminal.get`）。B4 在任务记录旁加一个 `core_id` 字段，派发时写入，对账时不一致就把任务记为目标已替换，不改键；字段缺失的旧记录保持现状。
- 新后端进入派发时（Rex 在 B5、tmux 在 B7 之后另立项）才扩 `RuntimeTarget`。新键形如 `rex:<endpoint_identity>/<session>/<block>`、`tmux:<endpoint_identity>/%N`，带哈希端点身份，避免两个 tmux socket 的 `%42` 撞键。今天 `RuntimeTarget::parse` 对 `rex:`、`tmux:` 返回 `invalid target runtime scheme`，存量记录里不可能出现这两个前缀，新旧键空间天然不相交。
- 目标解析最终只留一处：契约阶段把 `terminal_router` 的前缀判别与 `RuntimeTarget::parse` 合成一个解析函数，`RuntimeTarget` 作为它的派发视图保留；在此之前两处并存，但各自只认自己负责的前缀，不复制规则。

### 与进程级 `runtime.backend` 的关系

- **保留**：`RuntimeBackendSelection`（`runtime_adapter.rs`）继续决定 18 个公共工具走 TUI 还是 Core（`public_tool_route_for_selection`、`core_public_route`），默认 `tui`，环境与配置漂移拒绝，`fallback_allowed:false`。`herdr_core_socket` 的解析（`resolve_herdr_core_socket_path`）也是 `terminal.*` Core 后端的端点来源。`runtime.backend` 管「公共工具由谁执行」，`terminal.*` 管「这一次请求打到哪个终端」，两者正交：与今天 `herdr_core_explicit_readonly_call` 一样，`terminal.*` 的 Core 后端在 `runtime.backend=tui` 时同样可用，TUI 后端在 `herdr-core` 实例上同样可用，socket 不存在就报该端点不可用，不换后端。
- **被取代**：`herdr_mcp.core.terminals.{list,get,read,send}`（`progressive_skills.rs` 常量，`mcp.rs` 分派到 `herdr_core_explicit_readonly_call`）在功能上成为 `terminal.*` Core 后端的子集，迁移后保留为别名（G2）。
- **保持独立**：`herdr_mcp.core.status` 调的是 Core 的 `server.status`（`herdr_core_explicit_readonly_call` 的 `CORE_STATUS_METHOD` 分支），返回 Core 身份、进程、运行时长、终端计数、方法计数与能力摘要，属于服务器状态，不是终端寻址，不迁入 `terminal.*`，也不在 B2/B4 定义等价操作。
- **旧 `core:` 派发合同不变**：`agent.task.dispatch` 对 `core:<terminal>` 的现有行为保留，包括对 `reported=false` 的终端不带 `if` 发送并记 `report_only`（`prompt.rs` 派发分支「`reported=false` targets keep unconditional send」，测试 `prompt.rs` 中 `core:t71` 用例）。新旧两个入口只共用发送实现（今天是 `send_to_core_terminal_with_if` 经 `CORE_TERMINALS_SEND_METHOD` 调用的同一函数），准入各自判定，新的 `terminal.*` 写入口更严格。
- **显式 `core:` 目标是独立的 Core 端点选择（MP2 决策 A，2026-12-07）**：`runtime.backend` 只决定 legacy 工具的隐式/裸目标由谁执行，带 `core:<terminal>` 目标的 `herdr_prompt` 与包装的 `agent.task.dispatch` 一律访问已配置 Core，与主后端选择无关：主后端为 `tui` 时也只读 Core 基线（`terminal.get`），从不向 TUI 投递、不换后端，结果按 Core 语义返回（如忙态 `target_busy`、`not_delivered`、`fallback_allowed:false`）。反方向（主后端 `herdr-core`）包装 `agent.task.dispatch` 属 TUI 绑定方法，仍以 `tui_backend_isolation` 拒绝。回归：`terminal_router.rs` 的 `mp2_legacy_tools_follow_only_runtime_backend_while_explicit_terminal_read_crosses`；send 真正发生的证据由后续写回执切片（MP3）补。
- **顺序**：
  1. expand（B2/B3/B4）：`terminal.*` 加 Core、TUI 后端，Core 后端直接复用 `HerdrCoreClient` 的会话与校验函数，不复制参数校验；`core.terminals.*` 不动。
  2. migrate：`local_agent_skill.rs`、`progressive_skills/schemas.rs` 的方法目录与技能说明改为推荐 `terminal.*`；`core.terminals.*` 与旧派发改调同一个发送实现，各自保留原准入。
  3. contract：`core.terminals.*` 保留为别名（G2）；是否删除是以后单独的决策。`core.status` 与 `runtime.backend` 在 1.5 都不删。

### 公共合同影响

- **18 个工具冻结**：`contracts/epoch2.json` 恰好 18 个 `name`（`contract::tool_names`）。`terminal.*` 留在 `herdr_call` 下：`herdr_call` 的 `method` 是自由字符串，新增方法与后端不改任何工具 schema，所以**不需要 epoch**，也不搭 #1004 的 S6 三方契约升级。只有把终端提升为顶层工具才需要 epoch，本设计不提。
- 方法目录（`progressive_skills/schemas.rs`，经 `herdr_methods` 暴露）只做增量：新增写动词的 schema、结果里的 `backend` 与逐端点 `capabilities`。今天 `capabilities_json` 是全局常量，写动词开放后改为逐端点。
- **Edge/relay（#1122）**：今天整个命名空间对非回环调用方返回 `local_loopback_required`。Edge `limits.ts` `classifyRequestOp` 只把 `herdr_mcp.exec.wait` 与 `pane.wait_for_output` 两个 `herdr_call` 方法归为读，其余 `herdr_call` 一律 `mutating`；这在拒绝期间无害，但放行读之前必须把 `terminal.{list,read,search}` 归为读，写动词保持 `mutating`。依赖关系：B4、B5、B7 的写只对回环开放；B6 交付端点/对象 allowlist 与 Edge 分类之前，任何写动词不对 Edge/relay 开放。

### 写路径：Core → Rex → tmux

| 后端 | 条件写证据 | 限制 | 该切片必须证明 |
| --- | --- | --- | --- |
| Core | `terminal.send` 参数 `caller/force/if/terminal/text/timeout/wait`；`if` 为 `IdleOrWorking`（`idle`/`working`），描述 “Only type if the status is exactly this”；错误含 `status_mismatch`、`blocked`、`not_found`、`finished`、`unavailable`、`cancelled`、`config`、`invalid_params`；`SendResult` 必有 `turn`，另有 `started`、`status`。现有实现已把 `force`、`wait` 锁为 `false`，hello 前后核对 `expected_core_target`，`blocked` 映射为 `human_boundary_blocked`，`status_mismatch` 等映射为 `not_delivered`，传输与超时为 `unknown`（`runtime_adapter.rs` `CORE_TERMINALS_SEND_METHOD` 分支）。 | `if` 只比状态词，不核对前台进程或地址；`terminal.keys` 没有 `if`；标签可被任何同 UID 调用方改写；`send` 会等草稿发出或约 3s 静默，最长约 60s；监听者指纹是提示性的。 | ① 真 hc 上 `if` 与状态翻转并发时，不匹配即不输入（回读确认）；② 不报 7501 的程序下 `if` 的实际行为（预期 `status_mismatch`，未证实前对这类终端不带 `if` 写就拒绝）；③ 所有权只认 runtime 的创建记录：`run` 成功后由 runtime 持久化 `{core.id, address, created_ms, 创建操作 id}`，写入前核对记录与目标当前身份一致；`herdr_mcp_managed=true` 等标签（`CORE_MANAGED_LABEL_KEY`）不授予写入、清理或排除资格，因为 `terminal.label` 可对任意终端设置或删除标签，`terminal.run` 也接受调用方给的标签；**标签相同但没有创建记录的终端拒绝写入，且不发出任何输入**；④ `keys` 只开于有创建记录的终端，`enter`/`ctrl+c` 单独授权；⑤ `unknown` 永不重发，持久幂等键命中回放；⑥ `HERDR_MCP_READONLY` 下全部拒绝（`hc_mutation_guard`）；⑦ 启动已预留但创建回执丢失时，受影响范围内无法辨明的新终端一律不认领，也不作为 C1 根推导来源（见 C0 `768-phase2-core-routing.md`），能独立证明的既有终端不受影响。与 C0 对 C1/C3 的所有权判定共用同一条规则。 |
| Rex | 仅有 Heeler 证据：文本 `write`、paste `block.event` 单飞发送并区分已发/未发/未知（`RexBlockRequests.swift`）；没有原生轮次计数（`RexTurnState.swift`）。本项目适配器在网络之前拒绝一切写（`rex_terminal.rs` 文件头）。未见与 hc `if` 等价的条件写原语。 | `PATH` 中没有 `rex` 命令，B1 未做实机握手；验收环境按 G4 使用本机 Rex Server build 2256；兼容修订 12–24 只是当前客户端范围。 | ① 同一 attach 连接内先核对端点代际与 block 身份再写，写回执区分三态；② 断线、服务重启、block detached 一律 `unknown` 不重发；③ 只写经 `block_creator` 自建的 block；④ 在 G4 指定的 Rex 版本与环境上实机跑通。 |
| tmux | CLI 每次调用是独立客户端，`send-keys -t %N` 无前置条件；身份检查与输入是两条命令，只能缩小竞态。`after-*` hook 执行模型见下文「待决项：tmux `CMD_AFTERHOOK` 执行模型」。候选：单次调用内 `if-shell -F '#{==:#{pane_pid},N}' 'send-keys …'` 由服务端在同一命令队列内判定，尚未验证。 | 用户既有 socket 的 hook 与配置不可控；`%N` 跨重启不保证同一性。 | ① 只写 runtime 自建的隔离实例（独立 socket、空配置、无 hook，即待决项的模型 1）；② `if-shell -F` 守卫在 3.3–3.6 实测原子，否则拒绝无条件写；③ 回收只触及自建对象；④ 与只读切片共用分隔符与 nonce 纪律。 |

### 切片（对应 `TASKS.md` B2–B8）

每片单独可验证，回滚即撤掉新增后端或方法，旧路由不受影响。

| ID | 内容 | 依赖 | 验收（可测） | 不做 |
| --- | --- | --- | --- | --- |
| B2 | Core 作为 `terminal_router` 后端，只读 `list/read/search` | B1 | 隔离 hc 实例上：`list` 返回 `core:t…` 与 `core_ref_v1`，身份字段取 `core.id` 与监听者指纹；Core 重启后旧 ref 读可重新解析、指纹变化可见；`machine` 非空拒绝；与 tmux/Rex 混合聚合部分失败不影响其他端点；裸 `list` 含 Core 标识与元数据但无正文，裸 `search` 对 Core 的正文读取次数为零、切换 `runtime.backend` 后仍为零（G6）；`core.terminals.*` 与 18 工具回归不变 | 写；改 `core.terminals.*`；改 `runtime.backend` |
| B3 | Herdr TUI 作为后端，只读 | B1 | 隔离 Herdr server 上 `list/read/search`；`tui:w1:p1` 解析，裸 id、名称、角色被拒；server 重启后代际变化；裸 `list` 含 TUI 标识与元数据但无正文，裸 `search` 对 TUI 的正文读取次数为零、切换 `runtime.backend` 后仍为零（G6）；`runtime.backend=herdr-core` 实例上同样可读 | 写；按名称或角色寻址 |
| B4 | Core 写：有创建记录的终端上的 `run`、带 `if` 的 `send`、`keys` | B2 | **新入口 `terminal.*`**：上表 Core ①–⑦；构造一个与自建终端标签相同但无创建记录的终端，写入被拒且该终端未收到任何输入（回读与 `turn` 不变）；对不报 7501 的终端未证实 `if` 行为前拒绝写。**旧入口 `agent.task.dispatch` 的 `core:`**：合同不变，`prompt.rs` 既有 Core 派发测试（含 `reported=false` 不带 `if` 发送、记 `report_only`）不改一行且全部通过；两入口共用的发送函数只有一份 | 认领用户终端（G3）；`force=true`；`wait=true`；改旧派发合同；改 `core.status` |
| B5 | Rex 写 | B4 | 上表 Rex ①–④ | 数据通道、resize、实时视图 |
| B6 | #1122：端点/对象 allowlist、Edge/relay 放行、聚合范围 | B4 | 同一端点内给远端调用方授权对象 A、不授权对象 B：① 读 A 成功（正例，防止全拒也能通过）；② 读 B 被拒，且不触碰后端；③ 无选择器或显式选定该端点的 `list`/`search` 结果均不含 B（在默认或显式选定范围内含 A），B 不计入预算与摘要；④ 用已结算的同一 `client_request_id`（即便本地回环或有权调用方此前已结算）重放读 B，在账本查询与重放前即被拒，不返回账本摘要；⑤ 显式选中未授权端点被拒，不回退到其他端点；⑥ Edge `classifyRequestOp` 把三条读归为读、写保持 `mutating`；⑦ 回环行为不变 | 默认放开写 |
| B7 | tmux 受管实例写（兜底） | B5 | 上表 tmux ①–④ | 写用户既有 tmux 会话 |
| B8 | Zellij/WezTerm/kitty 按实测版本定顺序 | B5 | 每个候选给出真实版本探针、目标身份与条件写结论，只出结论不接入 | 先承诺写 |

### 已定决策（主 Agent 经主人授权，2026-12-04）

- **G1 端点登记**：Core 与 TUI 用内置别名 `core`/`tui`，端点取进程已解析的 socket，不新增配置登记，不改 `deny_unknown_fields` 配置格式。
- **G2 `herdr_mcp.core.terminals.*`**：迁移后保留为 `terminal.*` 的别名；删除是以后单独的决策。`herdr_mcp.core.status` 保持独立，不迁移。
- **G3 认领用户终端**：B4 在真 hc 上证实 `if` 语义之前，只写 runtime 有创建记录的对象。
- **G4 Rex 验收环境**：本机 Rex.app 1.0.0、Rex Server build 2256，socket `~/Library/Application Support/rex/server.sock`，CLI `~/Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex`。上文「当前命令环境找不到 `rex`」只指 `PATH` 中没有 `rex` 命令。
- **G5 tmux 写**：只写 runtime 自建的隔离实例，即 `CMD_AFTERHOOK` 待决项的模型 1；读仍按切片 1 的模型 2。
- **G6 聚合默认范围**：无选择器的 `list` 发现全部端点（内置 Core/TUI 加已登记 tmux/Rex），只返回标识与元数据，不带正文或预览；无选择器的 `search` 只搜已登记的 tmux/Rex，内置 Core/TUI（含当前 `runtime.backend` 所指后端）必须显式选定，切换 `runtime.backend` 不改变裸 `search` 读到的正文；无已登记端点时裸 `search` 提示如何从 `list` 选择，不静默扩大范围；不在默认范围内的端点不算失败，仅已选端点超时或未搜完才报部分结果。B6 前整个命名空间仅回环可用；B6 后先与调用方的端点、对象许可取交集，再枚举、读正文、计预算或返回摘要。B2/B3 验收加一条：裸 `search` 对内置 Core/TUI 的正文读取次数为零。
- **范围**：G1 与 G6 扩大了 #1120 原批准的「仅用户登记的本地端点」范围，依据是主人 2026-12-04 把 Core/TUI 统一到 `terminal.*` 的决定。
- **所有权**（B4 与 C1/C3 共用）：标签不授予写入、清理或排除资格；只认与端点、终端、操作记录相符的 runtime 创建回执。

### 现状与未覆盖项：旧 `core:` 回收路径（不是兼容承诺）

- **现状**：现存回收判定仍是标签式。`prompt.rs` `task_reclaim` 先读任务记录、核对父会话、受管地址与任务终态，之后 `reclaim_core_managed_terminal`（`runtime_adapter.rs`）只按 `herdr_mcp_managed` 与 `herdr_mcp_task_id` 标签判定，失败码为 `terminal_not_managed`、`terminal_task_mismatch`。本设计不改这条源码路径，但这是**当前实现与未覆盖项**的记录，不是对「用标签代替创建回执」的批准、豁免或兼容承诺；已批准的只有旧 `core:` 派发的**发送**行为保留（`report_only`、不带 `if`），清理所有权不在其内。
- **不得经旧入口绕过核验**：B4/C1/C3 的清理准入必须以匹配的创建回执为前提，不得借口旧入口改写、放宽或省略回执核验；旧入口不是绕过创建回执的背书，新 `terminal.*` 也不复用这条标签判定。
- **可测反例**：历史任务的目标地址（如 `core:t7`）与 `herdr_mcp_managed`、`herdr_mcp_task_id` 标签都与记录相符，但当前端点或创建回执不匹配、或无法核实（回执缺失、终端身份读不出、`terminal.get` 失败）时，必须拒绝清理并返回明确失败码，且不触碰目标：不发出 `terminal.kill`/`terminal.rm`（方法计数或会话日志可证零调用），目标终端存活、标签与任务终态（含 `turn`）均不改变。B4/C1/C3 的验收包含此反例。

## 切片 1 审查结论与待决项（来自 #1121 三轮对抗审查）

### 审阅结论（已随 #1126、#1130 合入；分隔符按 #1137 更新）

- **`argv` 与格式串纪律**：外部输入（端点别名、人类可读选择器、搜索词）不拼入 tmux 格式串或命令模板；传入 `tmux` argv 的外部数据仅限配置登记的绝对 socket 路径（`-S`）、严格 `%<数字>`（`-t`）和有界行数（`-S -<N>`）；格式串仅用常量模板（含内部随机 nonce），字段分隔符自 #1137 起改为每次调用随机生成的可打印 ASCII 哨兵 `__HMFS_<hex>__`（`tmux_terminal.rs` `FIELD_SEP_PREFIX`），原因是 Ubuntu 24.04 的 tmux 3.4 会转义或丢弃 `\x1f` 等 C0 控制字节；`compute_snapshot_id` 内部哈希仍用 `\x1f` 保持快照 ID 确定性。杜绝 `#()` 注入路径。
- **随机 nonce 帧标记**：单连接 `display-message PRE ; capture-pane ; display-message POST` 采用 `getrandom` 生成的 128-bit 随机小写 hex nonce；解析仅检验首尾行并核对 9 字段分隔结构与服务端/窗格身份，stdout 截断时完全不采信 `POST`，防止普通 pane 正文伪造完整标记。
- **漂移与截断语义**：单次抓屏完整度仅依据该次调用内的实时 `PRE`/`POST` 标记，不沿用先前 `list-panes` 快照；漂移比较覆盖 `alternate_on`、`history_size`、`history_limit`、`pane_height` 四项；状态判定严格遵循以下优先级：`unavailable`（`history` 模式下处于或切入 alternate screen）→ `truncated`（stdout/行/字节截断（含 stdout 截断导致的缺 `POST`）或仅 `history` 模式下 `history_limit > 0` 且 `history_size >= history_limit`）→ `unknown`（四项元数据漂移）→ `complete`；无截断时缺少或损坏 `POST` 标记直接按解析失败拒绝，不泛称为 `unknown`。
- **配置兼容与手动降级**：`config.json` 顶层保持 `deny_unknown_fields` 严格校验（避免拼写错误静默回退到默认后端或静默丢弃端点），空 `terminals` 时省略序列化；若写入非空 `terminals.tmux` 后需降级至 `v1.3.0` 及更早版本，必须先手动删除 `config.json` 中的 `terminals` 段。
- **准入模型**：仅 `config.json` 显式登记的本地端点可读（不自动发现、不读默认 socket），面向本机回环调用方（含免 bearer 的回环 `/mcp` 与本地 Unix IPC CLI）开放；#1121 审阅时发现非回环与 Edge/relay 调用方虽被拒绝（`local_loopback_required`），但同范围匹配 `client_request_id` 键可先重放已结算成功摘要（不含窗格正文、不执行 tmux）；合入版本已修正：`mcp.rs` `terminal_local_loopback_refusal` 覆盖整个 `herdr_mcp.terminal.*` 命名空间，在任何持久化账本查询、预留、重放与工具执行之前判定，并在分派处再判一次，因此经 Edge/relay 转发且持有同键的调用方只得到 `local_loopback_required`，拿不到已结算摘要。更细粒度的端点/对象 allowlist、Edge/relay 放行条件与聚合范围跟踪于 #1122（`v1.4.0`）。

### 待决项：tmux `CMD_AFTERHOOK` 执行模型

- **上游源码与静态审查事实**：上游 tmux 3.6b（`cmd-queue.c`）在执行带 `CMD_AFTERHOOK` 标记的命令（包含 `display-message`、`list-panes`、`capture-pane`、`list-sessions`、`list-windows`、`show-options`/`show-hooks`）时，按命令目标或当前上下文选会话，有配置且未屏蔽时可触发对应的 `after-*` hook。探测命令自身（如 `display-message`、`list-sessions`）会在会话级检查完成前就先触发当前会话的 `after-*` hook，且检查与抓屏之间亦存在 hook 变更窗口；因此**「先检查再拒绝」做不到严密**。
- **两个候选模型**（读取取模型 2；写入已定为模型 1，见 G5）：
  1. **只准入受管隔离端点**：仅允许接入由 runtime 创建或独立隔离配置的 tmux socket/实例，不直接接入用户任意既有 tmux 会话。代价：失去直接观测用户已有 tmux 会话的能力，并引入受管实例生命周期管理成本；收益：可将自定义 hook 触发面收敛在受管实例内。
  2. **登记即确认为信任边界**：将用户显式登记本地 socket 视为确认接受该 socket 既有配置与 hook 行为，不再以 `show-hooks` 探针冒充纯读保证。代价：无法在协议层阻止已登记会话的 `after-*` hook 执行；收益：实现简单，可直接只读观测用户既有 tmux 会话。
- **切片 1 取用模型 2**：显式登记即视为用户接受该 socket 的 hook 配置；`show-hooks` 四层探测（全局/会话/窗口/窗格）只作为尽力而为的拒绝条件，命中即 `tmux_hooks_present`，读不到、超限或出现无法解析的行即 `tmux_hook_check_failed`。窗口层必须查两次：tmux 按 hook 名自定作用域，`set-hook -w` 写入 `after-capture-pane` 这类会话级 hook 时落在会话表，只有按目标解析的 `show-hooks -t <window>` 能看到，而真正窗口级 hook（如 `pane-mode-changed`）只出现在显式窗口表 `show-hooks -w -t <window>`；窗格层使用 `show-hooks -p -t <pane>` 读显式窗格表，因为 `pane-died` 这类窗格级 hook 既不在窗口表也不在按目标解析的会话视图中。代码与文档均不声明读取命令「无副作用」：全局层探测本身是一条入队命令，会话级 `after-list-sessions`、`after-display-message` 只有在枚举会话或投递消息之后才可观察，所以在不可信服务器上这类 hook 可能在端点被拒绝之前已执行过一次。模型 1（只准入受管隔离端点）保留为后续加强选项。

### 切片 1 实装约束（已随 #1126 合入）

- **hook 输出失败关闭**：`show-hooks` 每行按「空行 / 裸 hook 名（未配置）/ `名称[序号] 命令` 已配置」分类；无法识别的非空行按 `tmux_hook_check_failed` 拒绝端点，不把解析失败当作「未配置 hook」。
- **标记行严格 UTF-8**：`PRE`/`POST` 标记行按严格 UTF-8 解码，非法字节按 `parse_error` 拒绝；只有标记之间的终端正文按有损解码，因为终端输出本身就是任意字节。
- **超时语义统一**：单命令超时 `tmux_timeout` 只置 `incomplete: true`，仅整体 15 s 截止 `deadline_exceeded` 置 `deadline_exceeded: true`；聚合 `list`/`search` 的单端点失败与单目标响应使用同一判定。
