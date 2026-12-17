# Active design work

`docs/_wip/` contains **active plans and design documents only**. Completed GA, release, migration, and acceptance evidence belongs under `docs/history/`.

Lifecycle:

- active design / implementation plan → keep here as Markdown;
- completed GA / release / migration evidence → move to `docs/history/`;
- reusable current product guidance → promote into `docs/i18n/<locale>/`, an ADR/current architecture document, or another maintained SSOT;
- one-off local data that may contain credentials or machine-specific state → keep outside the repository.

Current active WIP is limited to unresolved work: the 1.1 Browser Adapter Platform, browser control-plane settlement, DEV/STANDALONE/STORE extension distribution, modular progressive skills, the WebChat provider-adapter decoupling, the compat/rollback repeatable check, and the #626 grant-migration design.

## Current index

- Stable 1.0 release: [`../releases/v1.0.0.md`](../releases/v1.0.0.md).
- 1.0 roadmap and milestone history: [`../herdr-architecture-roadmap.md`](../herdr-architecture-roadmap.md).
- 1.1 release notes: [`../releases/v1.1.0.md`](../releases/v1.1.0.md).
- Archived 1.0 closeout ledger: [`../history/architecture/v1.0-status-closeout-20260923.md`](../history/architecture/v1.0-status-closeout-20260923.md).
- Archived beta.2 orchestration design: [`../history/architecture/v1.0-beta2-webchat-orchestration.md`](../history/architecture/v1.0-beta2-webchat-orchestration.md).
- Archived 1.0 performance/resource plan: [`../history/architecture/v1.0-performance-resource-plan.md`](../history/architecture/v1.0-performance-resource-plan.md).
- 1.1 core Browser Adapter Platform: [`v1.1-browser-adapter-platform.md`](v1.1-browser-adapter-platform.md).
- Archived 1.1 GA cutover checklist: [`../history/architecture/v1.1-ga-checklist.md`](../history/architecture/v1.1-ga-checklist.md).
- Archived 1.1 #586 UAT runbook: [`../history/architecture/v1.1-586-uat-runbook.md`](../history/architecture/v1.1-586-uat-runbook.md).
- Archived 1.1 semantic-route margin calibration (#622): [`../history/architecture/v1.1-semantic-route-margins-20261028.md`](../history/architecture/v1.1-semantic-route-margins-20261028.md).
- Archived 1.1 OpenCLI-parity audit (#586): [`../history/architecture/browserpage-opencli-parity-audit-586.md`](../history/architecture/browserpage-opencli-parity-audit-586.md).
- Archived 1.1 Jev re-measurement (T3): [`../history/architecture/v1.1-jev-remeasure-20261011.md`](../history/architecture/v1.1-jev-remeasure-20261011.md).
- Archived 1.1 consolidation plan: [`../history/architecture/v1.1-consolidation-plan-20261011.md`](../history/architecture/v1.1-consolidation-plan-20261011.md).
- Archived caller-grant-missing diagnosis (#626 background): [`../history/architecture/caller-grant-missing-20261013.md`](../history/architecture/caller-grant-missing-20261013.md).
- Active browser control-plane work: [`browser-control-plane.md`](browser-control-plane.md).
- Active WebChat provider-adapter diagnosis (ChatGPT/Claude/Grok decoupling): [`webchat-provider-adapters.md`](webchat-provider-adapters.md).
- Active progressive-skills work: [`modular-progressive-skills.md`](modular-progressive-skills.md).
- Active compat/rollback repeatable check: [`compat-rollback-check.md`](compat-rollback-check.md).
- Active #626 grant-migration design (permission surface, still in design): [`626-grant-migration-design.md`](626-grant-migration-design.md).
- Archived 1.2 herdr-core (`hc`) adapter probe (#767), input for the runtime-adapter decision (#768): [`../history/architecture/herdr-core-probe.md`](../history/architecture/herdr-core-probe.md).
- Active browser-extension package/Store work: [`browser-extension-development-and-store-release.md`](browser-extension-development-and-store-release.md). Historical pre-1.0 Store rollout detail lives under [`../history/architecture/browser-extension-development-and-store-release-20260829.md`](../history/architecture/browser-extension-development-and-store-release-20260829.md).
- Active v1.6 third-party OAuth 2.0 compatibility and client management design: [`v1.6-oauth-client-management.md`](v1.6-oauth-client-management.md).
