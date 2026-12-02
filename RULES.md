# Rules

Hard rules and code conventions promoted from FINDINGS.md after the same lesson
was recorded on 3 distinct review dates.

Entries use the template defined in [FINDINGS.md](FINDINGS.md). Each entry keeps
its one-line rule, the core reason it exists, and the distinct review dates that
promoted it; the full per-PR evidence lives in the Git history of this file.

---

**The acceptance trio (rollback, real-usage, NOT run) must appear in the landing merge commit body and in an acceptance PR comment—not only in a feature commit or the PR description.**
- After #609 landed the AGENTS.md rule, GitHub merge commits kept landing with title-only, feature-narrative, or CI-green bodies that omit the formal trio.
- Seen 18× (2026-10-13, 2026-10-23, 2026-10-24, 2026-10-27, 2026-10-28, 2026-10-31, 2026-11-01, 2026-11-02, 2026-11-03, 2026-11-05, 2026-11-09, 2026-11-10, 2026-11-17, 2026-11-18, 2026-11-19, 2026-11-20, 2026-11-28, 2026-11-30).

**Release notes must not claim an upgrade path that was not exercised end to end.**
- #604 (v1.1.0-rc.1 notes) said 1.0.x could update directly to rc.1; released 1.0.x updaters refuse it with `release manifest contract identity mismatch` (epoch 4 vs 5), found during PROD UAT.
- Seen 3× (2026-10-12, 2026-10-30, 2026-11-18).
