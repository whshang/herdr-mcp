# tests/

## Default suite (`npm run test:built`)

Runs the built-runtime regression lane (`tests/*.test.mjs`) plus `tests/manual/background_bind_test.mjs`. CI/release gates call `npm run test:built` directly; the historical `npm run build` TypeScript pre-step and the retired root `dist/` tests are gone.

| Area | Representative files |
|---|---|
| Skill pointer + bundled metadata | `herdr-skill.test.mjs` |
| Browser extension contracts | `browser-*`, `extension-*`, `page-assist-*`, `wake-hidden-timer-suspend.test.mjs` |
| WebChat adapters | `chatgpt-*`, `claude-adapter.test.mjs`, `gemini-adapter.test.mjs`, `grok-adapter.test.mjs` |
| Edge / Cloudflare surface | `cloudflare-*`, `contract-fixture.test.mjs`, `custom-domain-cutover-transaction.test.mjs` |
| Release surface | `release-surface.test.mjs`, `release-notes.test.mjs`, `rust-release-*.test.mjs`, `runtime-generation-cli.test.mjs` |
| Docs/command contracts | `docs-command-contract.test.mjs`, `cli-user-surface.test.mjs`, `platform-support-matrix.test.mjs`, `agent-install-doc.test.mjs` |
| Gates | `lint-findings.test.mjs`, `test-policy-lint.test.mjs`, `ci-test-selection.test.mjs` |

## Manual / integration (`tests/manual/`)

Most files here are not in `npm run test:built`; `background_bind_test.mjs` is the deliberate exception. Run the others explicitly when needed:

| File | When |
|---|---|
| `extension_smoke.mjs` | Extension static + pure logic |
| `background_bind_test.mjs` | Binding state machine with chrome mocks |

Prefer adding regressions to `*.test.mjs` so CI catches them.
