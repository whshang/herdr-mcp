# ChatGPT App identity history fixture

`history.json.gz` is a **minimal synthetic fixture**, not a copy of the historical
extension sources. For versions `0.1.121` through `0.1.129` it keeps only the
source lines that the probes in `tests/chatgpt-app-identity-history.test.mjs`
actually inspect: every string literal passed to `.includes(...)` or
`sourceSlice(...)` is a required marker, and every historical line containing at
least one marker is retained. The archive is 2.2 KB instead of 1.27 MB while
covering the same eight historical boundaries.

Shrinking is a sound transformation for these probes:

- a marker that is present stays present — its line is kept and its relative
  order against other kept lines is unchanged;
- a marker that was absent in the full source cannot appear when only lines are
  removed, so every historically `false` probe keeps returning `false`.

`provenance.json` records the full Git SHA and original source paths for each
version. Regenerate the archive with:

```bash
node tests/fixtures/chatgpt-app-identity-history/build-fixture.mjs
node --test tests/chatgpt-app-identity-history.test.mjs
```

Regeneration requires the recorded commits to still be reachable in this
repository's Git object database. If a historical scenario is intentionally
replaced, regenerate from the recorded full SHA and update `provenance.json` in
the same change; the test suite is the oracle for the reduced fixture.
