# Runtime 升级

*通过 A/B 升级让本机 runtime 更新不打断远程开发。*

herdr-mcp 把公网入口和本机 runtime 拆成两个独立的发布平面。

对 ChatGPT 来说，公网 Edge、OAuth issuer 和 MCP URL 应该长期稳定；对工作站来说，herdr-mcp runtime 可以升级、验证、切换和回滚，而不必让 ChatGPT Connector 跟着重连。

```text
ChatGPT
  │ stable MCP/OAuth origin
  ▼
Cloudflare Edge
  │ persistent workstation WSS
  ▼
herdr-link
  │ active generation pointer
  ├───────────────┐
  ▼               ▼
runtime A       runtime B
127.0.0.1:8772 127.0.0.1:8773
```

这就是 Runtime A/B。

## 它解决什么问题

如果公网入口直接指向某一个本机 runtime 进程，那么一次普通升级可能同时影响：

- HTTP/MCP 连接；
- OAuth identity；
- 正在进行的工具调用；
- ChatGPT Connector；
- 回滚路径。

A/B 把这些问题分开。

一个 candidate runtime 先在新的 loopback endpoint 启动并验证，通过 gate 后才成为 active。旧 generation 在需要时继续 drain 已经进入它的请求，并保留为 rollback 目标。

## Runtime generation 是什么

一个 generation 是本机某一份可独立访问的 herdr-mcp runtime 实例，例如：

```text
generation A
  endpoint: http://127.0.0.1:8772/mcp
  version: current stable

generation B
  endpoint: http://127.0.0.1:8773/mcp
  version: candidate
```

`herdr-link` 持有 active-generation pointer。Edge 并不需要知道端口切换细节；它只和同一个 workstation link 通信。

因此：

```text
切换 runtime ≠ 切换 Connector
```

这是整个机制最重要的边界。

## DEV / PROD 是 generation 之上的 provenance 平面

当前 runtime 在同一套 generation 机制之上提供明确的源码开发平面，但**不会**因此多出第三套长期 runtime 环境：

```text
PROD
  published / verified installed binary
  固定 recovery source

DEV
  带 source provenance 的 repo/worktree build
  作为 managed generation 激活
```

日常源码 dogfood 使用：

```bash
herdr-mcp dev status
herdr-mcp dev sync
herdr-mcp dev rollback
```

`dev sync` 在激活 repo-built DEV generation 前先固定当前 PROD binary/checksum，而且只有 server/Link generation reconcile 完成后才接受切换。`dev rollback` 回到这个固定 PROD source，不重新编译源码，也不猜“哪个 previous generation 才是稳定版”。底层 `bin/herdr-runtime-generation ...` 仍可用于实现/UAT，但不再是维护者日常源码 dogfood 的主入口。

Runtime DEV/PROD 与浏览器扩展的 DEV/STANDALONE/STORE 身份模型无关。

## A/B 不是进程管理器

Generation manager 不负责“随便启动任何命令”。

推荐流程是：

1. 构建 candidate；
2. 独立启动 candidate runtime；
3. 注册 generation；
4. 运行 health / contract gate；
5. activate；
6. 观察；
7. 成功后再回收旧 generation。

把 process creation 和 traffic activation 分开，可以让“新程序能不能启动”和“是否应该接生产请求”成为两个不同问题。

## CLI

```bash
bin/herdr-runtime-generation status

bin/herdr-runtime-generation register \
  --generation candidate-<id> \
  --endpoint http://127.0.0.1:8773/mcp \
  --runtime-version <version>

bin/herdr-runtime-generation activate --generation candidate-<id>

bin/herdr-runtime-generation rollback

bin/herdr-runtime-generation remove --generation candidate-<id>
```

生命周期 mutation 禁止使用 `launchctl submit`。launchd 的 inferred job 可能在命令退出后继续 replay，导致 rollback/update 等破坏性操作重复执行。需要独立进程时使用受管 lifecycle 命令；确需 launchd one-shot job 时，必须使用显式 plist，并设置 `RunAtLoad=true`、`KeepAlive=false`。

`status` 是第一入口。任何升级/回滚前都应该先知道：

- desired active；
- actual active；
- previous generation；
- last known good；
- candidate health。

不要根据上一次发布日志猜当前 active generation。

## Activation gate 检查什么

Candidate 只有在真实 loopback endpoint 上通过验证后才允许切流。

核心 gate 包括：

1. endpoint 可达；
2. runtime health / discovery 可用；
3. 真实 `tools/list` 可用；
4. public tool contract 与当前 contract epoch 匹配；
5. 如果声明 expected runtime version，则版本一致；
6. 必要时连续多个 observation window 保持健康。

当前 first-party DEV/PROD 的公共 Edge contract 是 **epoch 9 / 19 actions**，workstation Runtime Execution Contract 是 **epoch 7 / 18 tools**。紧邻上一代冻结的 epoch 6、epoch 5、epoch 4 与冻结的 epoch 2 catalog 仅作为有界的 rollback/compatibility 基线保留，epoch 3 仅属历史，公共 Edge epoch 3 身份仍作为非 DEV/PROD 的有界基线保留。具体 canonical hash 属于构建/发布事实，不应该作为一篇长期教程里的常量；实际激活以当前运行配置和冻结 contract 定义为准。

## 为什么 contract epoch 和 Runtime A/B 必须分开

A/B 适用于：

> **同一公开契约下，更换实现。**

例如：

- 修一个 fs bug；
- 改 snapshot fallback；
- 提升 exec 稳定性；
- 修 OAuth relay 内部实现但 public tool surface 不变。

如果 tools/list 本身发生不兼容变化，就是 contract migration：

```text
runtime implementation upgrade
    ≠
public MCP contract migration
```

后者会影响 ChatGPT tool snapshot、Edge identity、Link contract 以及新会话验收，需要单独的 epoch 迁移流程。

因此 `herdr-mcp update` 不应该被用来偷偷跨 contract epoch。

### 跨一个 epoch（N → N+1）

选择一个发布包含两个独立步骤：发现（discovery）与接纳（admission）。

**发现**回答“这台工作站下一步应该安装哪个发布”。它读取 GitHub releases 索引和当前通道上已证明的发布清单，只使用清单里的 `contract`、`state_schema`、`contract_migration` 和 `state_schema_migration`。本机能一步接纳的最高发布会被选中。最高发布不能一步接纳时，发现改为选中仍能通向该发布的第一跳，并把后续每一步写成精确的 `herdr-mcp update apply --manifest <url>`。一次命令只安装这一跳。如果没有任何已证明的发布能从本机通向最高发布，发现会拒绝，并写明本机 contract epoch、本机 state schema 和目标发布。

**接纳**随后在下载任何东西之前校验被选中的 manifest。所有已发布的 updater 都只实现“完全相等”这一种接纳：manifest 的 `contract` identity `{epoch, hash, tool_count}` 必须等于本机 Runtime 的 contract identity，否则以 `release manifest contract identity mismatch` fail closed。因此任何已发布的 v1.0.x（epoch 4）都无法在任何通道上直接 update 到 epoch 5 的发布，而且结果是拒绝，不是回退到另一个发布。

向前跨恰好一个 epoch 是**计划能力**，任何已发布的 updater 都尚未实现。它将来会写在 `runtime-manifest.json` 里：

```json
"contract": { "epoch": 5, "hash": "sha256:<epoch-5>", "tool_count": 18 },
"contract_migration": {
  "from": { "epoch": 4, "hash": "sha256:<epoch-4>", "tool_count": 18 },
  "state_schema_from": 15
}
```

这段声明属于 manifest 字节本身，因此会（在实现后）被现有的 manifest digest GitHub artifact attestation 覆盖。

计划中的接纳规则（`L` 为本机 contract identity，`M` 为清单中的 `contract`）：

1. `M == L`：普通同 contract 更新，行为不变。
2. `M != L`：仅当以下全部成立时接纳：`M.epoch == L.epoch + 1`；`contract_migration` 存在且格式合法；`contract_migration.from` 与 `L` 完全相等（epoch、hash、tool_count）；`contract_migration.state_schema_from` 等于本机 state schema；`manifest.state_schema` 等于本机 state schema。
3. 其他情况在安装任何东西之前就拒绝，并报出本机与目标 epoch：跨多个 epoch、epoch 更低、`from` hash/tool_count 不匹配、声明缺失或格式错误、`contract_migration` 内出现未知字段。

其余关卡全部保留并照常执行：manifest attestation、tag/source_ref identity、asset sha256、candidate probe、健康门控激活、update fence 与通道规则。在跨 epoch 更新中，下载后的 candidate 会按目标 contract `M`（而不是 `L`）验证。

`update auto` 与交互命令使用同一套发现和同一套接纳检查，因此它可以在完全相同的规则下跨一个（计划中的）epoch，且仍仅限 PROD + Stable。本协议不允许 state schema 迁移；schema 变更仍走显式的 major migration 路径。

### v1.0.4 bridge 是计划中、尚未发布的版本

常规的 v1.0.x → v1.1 路径是两步：先 `herdr-mcp update` 到 v1.0.4 epoch-4 bridge（contract identity 相同，属于普通同 contract 更新），再 `herdr-mcp update` 到第一个在 manifest 中声明 `contract_migration.from = epoch 4` 的 v1.1 发布（计划 v1.1.0-rc.2）。

v1.0.4 是**计划中、尚未发布**的 bridge。在它发布之前没有可安装的 bridge，v1.1.0-rc.1 也无法从 v1.0.x 到达。

v1.0.4 一旦发布，已发布的 v1.0.0–v1.0.3 可以正常更新到它。它的 `version` 输出还会打印一行包含 `contract epoch 2 / 18 tools` 的旧版兼容文本，因此这些已发布 updater 已有的 candidate probe 会接纳该 bridge。前台 `herdr-mcp update` 和 macOS 后台 stable scheduler（`update auto`）都会安装它。不需要手工安装。

第二步仍取决于计划中的 `contract_migration` 接纳规则，任何已发布的 updater 都尚未实现。v1.1.0-rc.1 没有声明 `contract_migration`，所以只有第一个作出该声明的 v1.1 发布（计划 v1.1.0-rc.2）才能从 v1.0.4 bridge 被接纳。

### 跨 epoch 之后的回滚

`herdr-mcp rollback` 重新激活上一个已安装的 generation（例如 1.1 → v1.0.4）。它属于 service 回滚，因此平台边界很重要：

- 在 macOS 上，一次成功的 install/activation 会记录一份 ready service rollback（上一份 service 定义和上一个 generation），`herdr-mcp rollback` 会重新校验并重新激活它；
- 在 Windows 上，公开 `herdr-mcp service rollback` 以 `state.db`（`runtime_generations` 与 `service_rollbacks`）作为单一事实源；Linux 不写入成功后的 service rollback 记录（`herdr-mcp service rollback --restore-split` 用于显式的 Linux/Windows 拓扑回退）。

两侧都是 state schema 15，所以不需要数据库恢复，但更新之后写入的持久状态不会被回退。在依赖它之前，先检查真实 service/state。

- `browser_dispatches.message_canonical_digest` 是一个可空的前向新增列，不是编号迁移。schema 15 的 epoch 4 binary 会打开同一个数据库并忽略该列；更早写入的行保持 `NULL` 并只走 raw 比对，属 fail-closed，而不是伪造 canonical 匹配。
- [PR #605](https://github.com/whshang/herdr-mcp/pull/605) 合并后，包含该修复的发布版本将在 1.1 重新注册时保留显式的 webchat-control 拒绝，因此回滚到 epoch 4 将不会放宽权限。

## 激活发生时会怎样

可以把 active pointer 理解成一个本机路由开关：

```text
切换前
new request → A

activate B

切换后
new request → B
existing request on A → A 上完成/drain
```

理想情况下：

- persistent WSS 不断；
- Edge URL 不变；
- OAuth issuer 不变；
- ChatGPT Connector 不变；
- 已经投递到旧 generation 的请求不会被重复投递到新 generation。

这也是为什么 activation 和 drain 要有明确语义。

## Rollback

如果 B 激活后暴露问题，不需要重新部署公网入口。

```bash
bin/herdr-runtime-generation status
bin/herdr-runtime-generation rollback
```

Rollback 让新请求回到 previous / last-good generation。

回滚前同样要观察真实状态：如果某个 mutation 已经在 B 上发生，回滚 runtime 不会自动回滚 Git、文件、远端服务或 Agent 行为。

Runtime rollback 是**执行环境回滚**，不是业务副作用回滚。

## 本机控制状态

Generation manager 使用本机 control/status state 保存：

- generation specs；
- desired active；
- revision；
- observed active；
- previous / last-good；
- activation observations。

这些文件属于 workstation 控制状态，不是仓库源码，也不应该保存 bearer secret。

Candidate endpoint 限制在 loopback，是为了保持“generation 是本机 runtime”的安全边界，不把 A/B 变成任意远端转发器。

## Heartbeat 如何让 Edge 知道版本变化

workstation link 在 heartbeat 中报告当前 active runtime identity，例如 generation / version 等运行信息。

因此 Edge 可以观察：

```text
workstation online
active generation changed
runtime version changed
```

不需要因为一次本机 A/B 切换重建 WSS。

公网状态可能在下一次 heartbeat 才收敛，所以刚 activate 后短时间内看到旧 version 并不等于切换失败；以本机 generation status + 后续 heartbeat 为准。

## 推荐升级流程

```text
Inspect current state
  ↓
Build candidate
  ↓
Start candidate on second loopback endpoint
  ↓
Register generation
  ↓
Validate health + tools contract
  ↓
Activate
  ↓
Observe real tool calls / heartbeat
  ↓
Keep old generation during observation
  ↓
Remove old generation only after confidence
```

如果任一步骤失败：

- candidate 尚未 activate：修 candidate，不影响 production；
- candidate 已 activate：先判断是否 rollback；
- mutation delivery 不确定：先重新观察，不重复执行发布动作。

## 从现有 v0.4.8 一键升级到 1.0

普通已 enrollment 用户只需要执行一条命令：

```bash
herdr-mcp update
```

用户**不需要**手动下载 1.0 binary、不需要自己运行 `update major-apply`、不需要删除或重建 Worker、不需要重新 pair 设备，也不需要重新添加 ChatGPT Connector。已经发布且不可修改的 v0.4.8 updater 会先发现仍保持 schema 5 / Runtime epoch 2 身份的 v0.4.9 migration bridge。bridge 只作为原 update job 的 detached worker 运行，成功路径不会把 v0.4.9 安装成 production service。它会下载并验签兼容的 schema 15 / Runtime Contract epoch 4 最终 Runtime，在精确 v0.4.8 service 仍然是 source 时调用已经验收过的 major migration，然后由新的 Runtime 对已有 Cloudflare Worker 做原地 reconcile。

Worker name 与公网 origin 保持不变；Durable Objects、secrets、已知可选 binding、已 enrollment 设备、OAuth issuer 和 Connector records 都保留。同一次 update job 中可能自动打开 Cloudflare 授权页面。若多个可访问 Cloudflare Account 都存在同名 Worker，则 fail-closed，用户可用非秘密的 `CLOUDFLARE_ACCOUNT_ID` 消歧。如果 v0.4.8 前台 updater 的有界等待先结束，而浏览器授权仍在进行，detached migration 会继续执行；不要求用户再输入第二条 update 命令。

迁移前会保存精确 v0.4.8 binary 与 schema-5 数据库 snapshot 作为 N-1 rollback material。如必须回退，显式使用 `herdr-mcp update major-rollback`。`update major-apply` 继续作为 bridge 内部及维护者恢复/UAT 的底层 primitive，不再是普通 v0.4.8 用户的升级步骤。

这条单命令路径只覆盖 schema-5 的 v0.4.8 → 1.0 边界。计划中的 v1.0.4 epoch-4 bridge 是另一条边界：该尚未发布的版本一旦存在，已发布的 v1.0.0–v1.0.3 会用前台 `herdr-mcp update` 和 macOS 后台 stable scheduler（`update auto`）安装它。见上一节。

## `herdr-mcp update` 适合做什么

`herdr-mcp update` 是受监督升级入口，它复用 generation 机制，而不是原地覆盖当前 active runtime。

适合：

- 同 contract epoch 的代码更新；
- 可以构建 candidate、跑 gate、切换和回滚的升级。

不适合：

- public tools contract 变化；
- Edge/OAuth identity 迁移；
- Custom Domain/DNS cutover；
- Herdr daemon 本体的任意跨边界升级。

这些是不同 release plane，应单独操作。

## 与 Edge 发布的关系

系统有两个主要 release plane：

```text
Public Edge plane
Worker / Durable Object / OAuth / public MCP relay

Local runtime plane
herdr-link / active runtime generation
```

它们应该尽量独立发布。

例如本机 `herdr_fs_*` bugfix 通常无需改 Worker；OAuth relay bugfix 通常也无需切本机 runtime generation。

分离 release plane 可以减少一次发布的爆炸半径。

## 安全规则

- candidate 必须使用 loopback endpoint；
- 当前 contract epoch 内，contract 不匹配的 candidate 不激活；
- 已投递请求不因切代而重复执行；
- 旧 generation drain 前不强杀；
- credential 不写进 generation control/status；
- 回滚 runtime 前后都重新观察 Git / Agent / 服务真实状态；
- contract migration、Edge deployment、Domain/DNS mutation 不混成一次普通 self-update。

## 升级之后：macOS 弹窗与旧版 Worker 信息

首次升级到 1.1 以及之后每次升级，操作员都会遇到两件事。

**一次性的 macOS “文稿” 授权弹窗。** 每次 runtime 更新都会在
`runtime/generations/rust-<sha256>/` 下安装新一代二进制。未签名的二进制在
macOS 上是一个新的隐私（TCC）身份，因此代表新一代去访问 `~/Documents`、
`~/Desktop` 或 `~/Downloads` 时会询问一次权限：

```text
"herdr-mcp" would like to access files in your Documents folder.
```

点击 **Allow** 即可，不需要其他操作，该授权对这一代二进制持续有效。runtime 的
隐式路径已经完全不再触碰这些目录：路径归类是纯词法比较（因为 APFS 大小写不敏感，
所以也不区分大小写），项目发现与 work-tailer scope 会跳过受保护目录而不是去探测它，
受保护的读、写、Git 元数据与命令都经过稳定的 broker（`HERDR_MCP_TCC_BROKER=1`）
或已经拥有该目录权限的 Herdr pane。唯一仍可能触达弹窗的是符号链接回退解析，而它是
有界的，因此只会让那一次判断降级，不会把控制链路卡住。所以待处理的弹窗不再拖住
无关的控制请求；真正需要读取该受保护目录的访问仍会等到弹窗被回答，
`herdr-mcp doctor` 会报告最终状态。更新结果里还会带一条
`macos_documents_tcc_prompt` 提示，避免无人值守的升级被误判为控制面故障。

**`v1.1.0-rc.8` 及更早的 updater 会报 `ok: false`。** 那些 updater 把独立的
fleet Worker 发布串联进了 runtime 结果，所以只要 Worker 凭据或 reconcile 出问题，
升级就会以 `ok: false` 和 `update_succeeded_worker_update_required` 结束——即使
runtime 更新已提交且健康门禁已通过。这是预期行为，不是升级失败。pre-`v1.1.0-rc.9` 的 updater
仍可能在只更新 runtime 时尝试那次 Worker 步骤（例如在 stable 或 preview 通道用
`update apply --manifest <更新的 manifest>`，而本机装的还是旧 runtime）；该尝试对
runtime 是非致命的，runtime 已经更新完成，只把下面这条独立的 Worker 发布留给你。
请先确认 runtime：

```bash
herdr-mcp --version
herdr-mcp update status
herdr-mcp doctor
```

`update status` 用 `runtime_outcome` 归类已记录的 runtime 作业，因此即使记录的
detail 仍带着旧版 Worker 文本，成功的 runtime 也会被报告为成功。更新 fleet Worker
是独立的、显式的操作员步骤：

```bash
herdr-mcp worker update
```

从 `v1.1.0-rc.9` 起 `update apply` 只更新 runtime：Worker 落后只是一条非致命的
`worker_update_required` 提示，带 `next_action: herdr-mcp worker update`，顶层结果
仍为 `ok: true`。

## 升级说明：tmux 写入默认关闭与单进程服务迁移

### 行为变更：tmux 写入默认关闭

自 1.5+ 起，针对已登记 `terminals.tmux` 端点的 `herdr_mcp.terminal.{run,send,keys,kill}` **默认关闭**。未显式授权写入时，所有写调用一律以 `write_opt_in_required` 失败关闭，能力摘要中写动词显示 `unavailable`（`write_opt_in: false`）。

如果现有 `config.json` 已配置 `terminals.tmux` 且你确实需要允许受管窗格写入，请将对应别名加入 `terminals.tmux_write_opt_in`：

```json
{
  "terminals": {
    "tmux": {
      "default": "/tmp/tmux-501/default"
    },
    "tmux_write_opt_in": [
      "default"
    ]
  }
}
```

### 单进程服务迁移（macOS、Linux 与 Windows）

`herdr-mcp` 提供了显式单宿主服务形态（`herdr-mcp host run`），将原有的 3–4 个拆分后台进程（server、Link、Herdr supervisor、watchdog）收敛为单一受保护宿主进程，同时保留 macOS TCC broker 不变（`broker_retirement_state`: `retained_compatibility`）。

**生产环境迁移必须由主人从独立本地终端手动执行**——绝不能在受管 `herdr_exec` 会话内运行（检测到 `HERDR_MCP_EXEC_ID` 会拒绝），也不能由 CI 或无人值守 Agent 自动执行。

macOS 迁移命令（`crates/herdr-mcp/src/service_manager/macos/migrate.rs`）：

```bash
herdr-mcp host migrate --dry-run
herdr-mcp host migrate --execute
herdr-mcp host migrate --execute --force
herdr-mcp host migrate --execute --app
herdr-mcp host migrate --restore-bare
herdr-mcp host migrate --restore-split
```

Linux 与 Windows 显式回滚（`crates/herdr-mcp/src/linux_service_manager/migration.rs`、`crates/herdr-mcp/src/windows_rollback.rs`）：

```bash
herdr-mcp service rollback
herdr-mcp service rollback --restore-split
```

各命令行为说明：

- `herdr-mcp host migrate` / `herdr-mcp host migrate --dry-run`：只读盘点与预检（`preflight_ok`、`preflight_issues`）、LaunchAgent/TCC 状态检查及迁移日志摘要，不改动任何服务文件。
- `herdr-mcp host migrate --execute`：带持久化日志的 split→单宿主切换。暂存目标代际与单宿主 plist、备份拆分 plist 与 forward archive、校验 TCC 授权（未就绪时以 `tcc_authorization_required` 暂停，除非显式传 `--force`）、先停止旧 Link/server/supervisor 并留下退出证明后再启动单宿主，并通过健康与单 Link 校验后提交。提交前任意失败都会自动中止并回退到拆分拓扑；一旦 `cutover_committed=true` 则绝不自动回退。
- `herdr-mcp host migrate --execute --app`：在 macOS 上显式选择从 `split_candidate_v1` 或裸 `single_host_v1` 切换至本机签名的 `~/Applications/Herdr MCP.app`（`single_host_app_v1`；必须配合 `--execute`，不可与 `--dry-run`、`--force` 或 `--restore-split` 混用）。首次切换会以 `authorization_required`（退出码 2）暂停，按提示运行 `herdr-mcp permissions grant` 完成一次性完全磁盘访问授权后，再次运行 `herdr-mcp host migrate --execute --app` 即可提交切换，后续更新将沿用同一本机签名身份并保持 TCC 授权。
- `herdr-mcp host migrate --restore-bare`：在 macOS 上显式从 `single_host_app_v1` 恢复至已保存的 App 前裸 `single_host_v1` 代次（不可与 `--dry-run`、`--execute`、`--force`、`--app` 或 `--restore-split` 混用）。
- `herdr-mcp host migrate --restore-split`：提交后的显式反向迁移（不可与 `--dry-run`、`--execute`、`--force` 混用）。使用独立反向日志、forward archive 与单宿主恢复备份停止单宿主、恢复拆分 plist、核验文件哈希/MCP/TCC/单 Link，并生成不含秘密的生产演练核对单证据；中途失败会精确恢复为单宿主状态。跨越 TCC 边界后可能需要重新授予受保护目录权限。Linux 与 Windows 不支持 `host migrate`，通过 `herdr-mcp service rollback --restore-split` 执行显式拓扑回退；Windows 另提供基于 `state.db`（`runtime_generations` + `service_rollbacks`）的公开 `herdr-mcp service rollback`。
- Windows 实机迁移操作约束：经 `hc exec` / `hc run` 运行的命令处于作业对象（Job Object）内，命令退出时会杀掉 `install` 拉起的后代进程；Windows 实机执行 `install` 必须通过 `Win32_Process::Create`（如 `Invoke-CimMethod Win32_Process Create`）脱离作业运行。

## 验收标准

一次成功 A/B 升级至少证明：

- candidate 独立健康；
- 当前 public contract gate 通过；
- active generation 已改变；
- Edge heartbeat 收敛到新 runtime identity；
- 新请求进入新 generation；
- Connector/OAuth URL 没有变化；
- 至少一次真实 MCP tool call 通过；
- rollback target 仍然存在于观察窗口内。

这时才算“本机 runtime 升级完成”，而不是仅仅“新进程启动成功”。

相关内容：

- [Cloudflare Edge 部署](cloudflare-edge-deployment.md)
- [CLI 参考](cli-reference.md)
- [故障排查](troubleshooting.md)
- [架构](architecture.md)
