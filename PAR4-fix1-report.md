# PAR4 fix2 报告

- 改动：统一 `provider_capabilities_json` 的写能力参数；`herdr_inspect` 摘要现在按 tmux 端点的 `tmux_write_opt_in` 投影写能力。
- 测试：新增摘要投影断言，覆盖未 opt-in 时 `send`、`keys` 为 `unavailable`，以及 opt-in 后为 `supported`。
- 主线：已执行 `git fetch origin main`；`origin/main` 未移动，无需 rebase。
- 验证：`cargo fmt --check` 通过。
- 验证：`npm ci` 通过；`npm run test:edge` 通过，668 passed、0 failed。
- 验证：`~/.local/bin/cargo-slot cargo clippy -p herdr-mcp --all-targets -j4 -- -D warnings` 通过。
- 验证：`~/.local/bin/cargo-slot cargo build -p herdr-mcp --bin herdr-mcp -j4` 通过。
- 验证：`TMPDIR=/tmp/PAR4f2`、`NO_PROXY=127.0.0.1,localhost,::1` 下完整 bin 测试通过，2564 passed、0 failed、9 ignored。
- 未执行：真实 tmux 端点写入和生产服务/Link 操作；本任务仅验证配置投影，且禁止生产生命周期变更。
- 风险：测试使用临时配置和 `/tmp/tmux.sock` 字面路径，不连接真实 tmux 服务。
- 提交：以最终 `git log -1` 为准。
