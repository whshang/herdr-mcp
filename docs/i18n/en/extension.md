# Browser extension

*Continuity, Browser Control Center, and the experimental local bridge.*

The herdr-mcp browser extension is an **optional browser layer** on top of a working MCP Connector. It is not a second agent runtime and it is not required for the first workstation connection.

It owns three browser-side problems:

| Surface | Problem it solves | Detailed document |
| --- | --- | --- |
| Continuity | How local completion returns to, recovers, or hands off the correct Web conversation | [Browser Continuity](browser-continuity.md) |
| Control Center | How Chrome Side Panel observes workspaces, panes, and agents and manages binding / pinned target | [Browser Control Center](browser-control-center.md) |
| JSON → MCP bridge | How a Web AI without a native MCP Connector can use local tools through a bounded JSON protocol | Experimental opt-in: disabled by default in extension Settings |

Queue beside the ChatGPT composer is a browser interaction primitive: it waits for the current reply to finish, then sends an explicit next-turn user instruction. It does not interrupt generation.

See [Browser extension privacy policy](privacy.md) for data handling and permissions.

## Installation identities: STORE / STANDALONE / DEV

Extension identity is independent from the Runtime DEV/PROD plane:

| Channel | Purpose | Chromium identity |
| --- | --- | --- |
| **STORE** | default for ordinary users | fixed Chrome Web Store identity, updated by the store |
| **STANDALONE** | GitHub/manual independent distribution | fixed non-Store identity; moving the install directory does not change the ID |
| **DEV** | source development | Load unpacked from repo/worktree `extension/`; ID is path-derived |

Current runtimes support STORE / STANDALONE / DEV Native Host ownership. STANDALONE uses a fixed non-Store identity; a path-derived DEV build must not masquerade as standalone. Older runtimes may expose fewer channels, so inspect the installed runtime before changing ownership.

Default to the [official Herdr Chrome Web Store extension](https://chromewebstore.google.com/detail/kpcengcaammanfnbclapecdgahdmhanp). Use STANDALONE only when Store distribution is not appropriate and the installed runtime explicitly supports it. DEV is for source development only.

A current runtime can materialize a Load-unpacked STANDALONE copy directly from the GitHub repository without cloning the source tree:

```bash
herdr-mcp extension standalone install
herdr-mcp native-host use standalone
```

A release runtime defaults to its immutable compile-time source commit; only a development build without a verifiable build commit falls back to `main`. Use `herdr-mcp extension standalone install --ref main` when development explicitly needs the latest repository source.

Runtimes that advertise `--path` may choose the Chrome-facing Load-unpacked path explicitly:

```bash
herdr-mcp extension standalone install --ref <release-tag-or-commit> --path ~/Documents/herdr-mcp/extension
```

`--path` is optional and defaults to `~/Documents/herdr-mcp/extension`. A custom path must resolve below the user's HOME. The managed copy always stays at `~/.config/herdr-mcp/extensions/standalone/current`, and the selected path is a stable symlink to it, so changing `--path` does not change the standalone extension identity. An explicitly requested path that is already occupied fails closed instead of being overwritten; a default-path conflict is left untouched and the installer falls back to the managed path. Run `herdr-mcp extension standalone status` and use its `chrome.load_unpacked_path` value when automation needs the exact directory to select in `chrome://extensions` → Developer mode → Load unpacked; future updates reuse the same path. That value is the Chrome-facing path recorded by the last install, read from `~/.config` state, so it stays stable even when macOS permissions prevent inspecting `~/Documents`; `user_visible_path.status` reports that alias inspection as `unverified` without changing `chrome.load_unpacked_path`.

The installer resolves the requested ref to an immutable commit SHA and downloads only Git-tracked files below that commit's `extension/` tree. Every file remains byte-identical to the repository source except `manifest.json`, where Herdr injects the public `key` required for the fixed STANDALONE extension ID. The repo/worktree DEV manifest is never modified. `herdr-mcp extension standalone status` reports the installed commit, version, ID, and path.

The extension package workflow (`.github/workflows/extension-store.yml`) also emits a manual package alongside the Store ZIP. `herdr-mcp-extension-X.Y.Z.zip` is the Chrome Web Store upload package; `herdr-mcp-extension-standalone-X.Y.Z.zip` and its `.sha256` sidecar are for manual **Load unpacked**. Only the standalone ZIP carries the public fixed manifest `key` that preserves the STANDALONE Chromium ID required by Native Messaging, so never load the Store ZIP manually. Verify it with `shasum -a 256 -c herdr-mcp-extension-standalone-X.Y.Z.zip.sha256` and extract it into a clean directory instead of overlaying an older version.

A Runtime update also re-stages the managed STANDALONE copy: `herdr-mcp update apply` downloads the extension tree of the release it installs into `~/.config/herdr-mcp/extensions/standalone/current` when a STANDALONE install already exists. The browser keeps executing the extension code it loaded, so the extension is only updated after a Reload in `chrome://extensions`. `herdr-mcp doctor` reports `WARN standalone-extension-version state=reload_pending` while the staged extension is newer than the one the browser registered, and `WARN standalone-extension-version state=extension_stale` when the staged copy does not belong to the running runtime release; the stale line names the exact fix command `herdr-mcp extension standalone install`. Both the CLI install and the update-time staging keep the managed tree private instead of inheriting a permissive umask: the staged directories are created `0700` and every file, including `state.json`, is `0600`, and a re-stage replaces an earlier looser mode.

On macOS, also run `herdr-mcp doctor` after installing or updating STANDALONE. `standalone status` describes the managed files on disk; `doctor` additionally scans the user-data roots of the Chromium browsers on the machine (Google Chrome, Chrome Beta/Canary, Chromium, Brave, Microsoft Edge, Arc, Helium, and ego lite), reads only the Herdr extension's exact entry in each profile's preferences, and compares that browser's active Load-unpacked path with the managed path above. Every `loaded[]` entry names the `browser` and `profile` it came from, and `state=loaded` means at least one probed browser loads the managed path, so a workstation that runs ego lite instead of Google Chrome is reported correctly; `state=chrome_not_found` now only means no known Chromium user-data root exists at all. It accepts either the managed `~/.config/herdr-mcp/extensions/standalone/current` directory or the Chrome-facing path recorded by the last install. That recorded path is read from `~/.config` state and compared as a stable string, so changing `--path`, or macOS denying read access to `~/Documents`, does not produce a false `drift`. If it reports `WARN standalone-extension-load state=drift`, the same fixed extension ID is being loaded from another directory, commonly an older Downloads or development copy. Open `chrome://extensions`, find the Herdr extension, and load/reload it from the `expected` path reported by `doctor`. Do not switch Native Host channels, delete extension data, or copy credentials merely to repair this path mismatch. The check is diagnostic only: it never rewrites browser configuration or reloads tabs.

After choosing a channel, verify:

```bash
herdr-mcp native-host status
```

The active channel, extension identity, Native Host, and current runtime generation must agree. STORE updates through Chrome Web Store, STANDALONE through formal independent packages, and DEV through an explicit developer Reload. Refresh long-lived Web pages after an extension update so they receive the current content script.

Current 1.1 development builds request required `<all_urls>` host access when the extension is installed or loaded so Generic Web BrowserPage tasks do not need a separate permission prompt for every new site. Upgrading from an older build with narrower host permissions may therefore require one Chrome permission acknowledgment. After that acknowledgment, Herdr does not request per-site host permissions at runtime.

## Entrypoints and state objects

| Concept / entrypoint | One responsibility |
| --- | --- |
| Toolbar icon | open the Side Panel Control Center |
| HUD | compact current-page status, Auto, manual continue/handoff |
| Control Center | workspace binding, Pinned Target, local observation and human control |
| Queue | send the next explicit user message after the current reply ends |
| Workspace Binding | which long-lived workspace owns this Project / conversation |
| Pinned Target | which pane / agent the next human control explicitly targets |
| Herdr Focus | the pane currently viewed in Herdr UI; it must not silently replace binding or pinned target |

Why these states are separate, and how recovery/handoff works, belongs to [Browser Continuity](browser-continuity.md) and [Browser Control Center](browser-control-center.md) as their respective SSOTs. This overview intentionally does not repeat those implementation details.

## Local security boundary

The extension does not place the Herdr bearer in page JavaScript, the service worker, or browser storage:

```text
page content script / Side Panel
          ↓
Chrome Extension Service Worker
          ↓ Native Messaging
local Host
          ↓ Unix socket (0600)
herdr-mcp Rust runtime
```

The browser owns interaction and visualization; Native Host is the trusted local bridge; the runtime still owns tool schemas, managed-root checks, permissions, and mutation boundaries. Public OAuth/MCP and local Native Messaging are separate trust boundaries.

## Linux and Google Chrome

macOS and Linux use the same Native Messaging contract. The managed runtime listens on the mode-`0600` socket `~/.config/herdr-mcp/extension.sock`. The browser manifest allows exactly one `chrome-extension://<id>/` origin and points at the stable wrapper `~/.config/herdr-mcp/native/herdr-extension-host`. That wrapper runs the colocated runtime copy as `herdr-mcp extension-host`. The host does not accept the loopback bearer; anonymous TCP to `127.0.0.1:8772` stays denied.

`herdr-mcp native-host install` always registers Google Chrome. Chromium, Chrome for Testing, Chrome Beta, Chrome Dev (`google-chrome-unstable`), Brave, and Microsoft Edge are registered only when that browser's config directory already exists. Linux manifest directories:

| Browser | Manifest directory |
| --- | --- |
| Google Chrome | `~/.config/google-chrome/NativeMessagingHosts/dev.herdr.mcp.json` |
| Chromium | `~/.config/chromium/NativeMessagingHosts/dev.herdr.mcp.json` |
| Chrome for Testing | `~/.config/google-chrome-for-testing/NativeMessagingHosts/dev.herdr.mcp.json` |

When `XDG_CONFIG_HOME` is an absolute path and this is the process home, those directories are created under `$XDG_CONFIG_HOME` instead of `~/.config`. A hand-written manifest that does not point at the managed wrapper is foreign; remove it before `native-host install`, which refuses to take over an unowned host file.

Chrome launched with `--user-data-dir` reads native hosts from `<user-data-dir>/NativeMessagingHosts/`, not the default config directory. Repeat `--user-data-dir` on `native-host install` or `native-host use`. `native-host status` lists those directories and `native-host rollback` restores the previous set. The profile directory must already exist and must not be a symlink.

The socket is created by the managed runtime, not by `native-host install`. `herdr-mcp service install` (also what an update and `herdr-mcp dev sync` run) rewrites the user systemd unit or the detached-process environment with `HERDR_EXTENSION_IPC_SOCKET` and restarts the runtime. A `service restart` of a unit written by an older runtime does not add that variable. After the new runtime is up, register the channel and restart Chrome so it launches the host:

```bash
herdr-mcp service install
herdr-mcp native-host use standalone
# or: herdr-mcp native-host install
herdr-mcp native-host status
```

Then reload the extension (or restart Chrome) and confirm `herdr-mcp webchat endpoints` shows the browser endpoint. `extension.sock` should be a mode-`0600` socket owned by your user.

## First use

1. Make sure Runtime + ChatGPT Connector already work.
2. Choose STORE / STANDALONE / DEV and verify `herdr-mcp native-host status`.
3. Open a supported Web page and the Side Panel.
4. Bind the page to the intended workspace.
5. Keep Auto off while you verify status, Pinned Target, and manual controls.
6. Enable scoped Continuity automation only when you actually need unattended long-running work.

Settings keep the common path short: language, the ChatGPT Project Auto capability gate, and supported WebChat site access stay visible. Experimental sites, Page Assist, local connection details, continuity templates, and timing controls are collapsed until needed. Workspace binding remains in the Side Panel/HUD where its current-page context is visible; registered WebChat endpoints are controllable by default and no longer expose a separate WebChat Control toggle.

For semantic Auto, the extension has no provider credential or endpoint settings. It calls the local Herdr Runtime, which owns one semantic route pool with exactly two configuration layers: mode-`0600` `config.json` for the workstation and the authenticated Cloudflare Worker route pool shared across enrolled workstations. Local routes take precedence for each typed/chat capability. Both layers use the same `name / protocol / url / model / api_key` route object schema; `decision` and `decision-vercel` imply typed evaluation, while `openai-chat` implies chat; shell/process environment is not a semantic-provider configuration source. Ordinary Auto uses typed evaluation routes (Jev) -> chat routes (LLM) -> bounded script fallback; Goal-aware Auto can use Jev as an advisory semantic prior for the existing LLM Goal Supervisor. Configuration order is route priority; later routes are bounded fallbacks after failure/cooldown. Typed and chat routes share bounded per-route attempts, separate total deadlines, cooldown, and serial failover. Existing `config.toml` migrates once to JSON. The script fallback keeps basic Auto available without a semantic provider, while Work Memory/TODO evidence and deterministic safety guards remain authoritative. No `decision-vercel` route is part of the default pool: on the Vercel free tier every evaluation model returns HTTP `403` `RestrictedModelsError`, so add one explicitly only when the owning Vercel team has paid AI Gateway credits, and keep it after routes known to answer.

1.0 browser support covers ChatGPT, Claude, and Grok. Their registered WebChat endpoints are controllable by default; Project / Project-chat surfaces additionally expose workspace binding, while global new-chat/home surfaces have no workspace binding until a Project or conversation scope exists. ChatGPT additionally supports conversation `create`, archive, and self-handoff. Claude and Grok support signed-in session dispatch, settled results, and reload recovery. Gemini stays opt-in experimental and is outside the 1.0 acceptance boundary.

The z.ai / DeepSeek JSON → MCP integrations are experimental and disabled by default; enable them explicitly in Herdr experimental settings.

## Release and maintenance boundary

STORE / STANDALONE / DEV identities may coexist, but the managed Native Messaging manifest has one active owner. `contracts/browser-extension-store.json` is the machine-readable SSOT for Store identity; `contracts/browser-extension-standalone.json` is the SSOT for Standalone; DEV remains path-derived.

After `native-host use store` / `use standalone` / `use dev`, refresh supported pages that were already open. Extension versions evolve independently from the Rust runtime; only a new Native Host identity/channel contract requires matching runtime support.

Maintainer release details live in `docs/_wip/browser-extension-development-and-store-release.md` and `AGENTS.md`.
