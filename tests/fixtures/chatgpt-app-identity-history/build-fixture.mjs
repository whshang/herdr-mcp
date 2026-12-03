#!/usr/bin/env node

// Regenerate the minimal ChatGPT App identity history fixture.
//
// The fixture is intentionally NOT a copy of the historical extension sources.
// It keeps only the source lines the probes in
// `tests/chatgpt-app-identity-history.test.mjs` actually inspect: every string
// literal passed to `.includes(...)` or `sourceSlice(...)` is treated as a
// required marker, and every historical line containing at least one marker is
// retained.
//
// Shrinking is a sound transformation for these probes:
// - a required marker that is present stays present (its line is kept, and its
//   relative order against other kept lines is unchanged);
// - a marker that was absent in the full source cannot appear when only lines
//   are removed, so every historically `false` probe keeps returning `false`.
// The test suite is the oracle: run `node --test tests/chatgpt-app-identity-history.test.mjs`
// after regenerating.
//
// Usage:
//   node tests/fixtures/chatgpt-app-identity-history/build-fixture.mjs
//
// Requires the historical commits (see `provenance.json`) to still be reachable
// in this repository's Git object database.

import { execFileSync } from "node:child_process";
import { gzipSync } from "node:zlib";
import { readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(HERE, "..", "..", "..");
const TEST_FILE = path.join(REPO_ROOT, "tests", "chatgpt-app-identity-history.test.mjs");
const PROVENANCE_FILE = path.join(HERE, "provenance.json");
const OUTPUT_FILE = path.join(HERE, "history.json.gz");

const SOURCE_KEYS = {
  background: "extension/background.js",
  wake: "extension/content/wake.js",
  adapter: "extension/content/injector/chatgpt.js",
};

function stringLiteralsAt(text, index) {
  const literals = [];
  let depth = 0;
  for (let cursor = index; cursor < text.length; cursor += 1) {
    const char = text[cursor];
    if (char === "(") {
      depth += 1;
      continue;
    }
    if (char === ")") {
      depth -= 1;
      if (depth === 0) break;
      continue;
    }
    if (char === '"' || char === "'") {
      const quote = char;
      let cursorInner = cursor + 1;
      const buffer = [];
      while (cursorInner < text.length) {
        if (text[cursorInner] === "\\") {
          buffer.push(text[cursorInner + 1]);
          cursorInner += 2;
          continue;
        }
        if (text[cursorInner] === quote) break;
        buffer.push(text[cursorInner]);
        cursorInner += 1;
      }
      literals.push(buffer.join(""));
      cursor = cursorInner;
    }
  }
  return literals;
}

function probeMarkers() {
  const source = readFileSync(TEST_FILE, "utf8");
  const markers = new Set();
  for (const pattern of [/\.includes\(/g, /sourceSlice\(/g]) {
    for (const match of source.matchAll(pattern)) {
      for (const literal of stringLiteralsAt(source, match.index + match[0].length - 1)) {
        if (literal) markers.add(literal);
      }
    }
  }
  return [...markers];
}

function gitShow(sha, file) {
  return execFileSync("git", ["show", `${sha}:${file}`], {
    cwd: REPO_ROOT,
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
  });
}

function main() {
  const markers = probeMarkers();
  const provenance = JSON.parse(readFileSync(PROVENANCE_FILE, "utf8"));
  const history = {};
  for (const version of Object.keys(provenance).sort()) {
    const entry = { version };
    for (const [key, file] of Object.entries(SOURCE_KEYS)) {
      const source = gitShow(provenance[version].sha, file);
      const kept = source.split("\n").filter((line) => markers.some((marker) => line.includes(marker)));
      entry[key] = kept.join("\n") + "\n";
    }
    history[version] = entry;
  }
  const payload = gzipSync(Buffer.from(JSON.stringify(history), "utf8"), { mtime: 0 });
  writeFileSync(OUTPUT_FILE, payload);
  process.stdout.write(
    `wrote ${path.relative(REPO_ROOT, OUTPUT_FILE)} (${payload.length} bytes, ${markers.length} markers)\n`,
  );
}

main();
