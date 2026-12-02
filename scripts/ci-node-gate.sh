#!/usr/bin/env bash
set -euo pipefail

MODE="${1:-full}"

case "${MODE}" in
  full)
    exec scripts/release-gate.sh node
    ;;
  docs)
    npm ci
    npm run build:site
    doc_tests=()
    while IFS= read -r doc_test; do
      [ -n "${doc_test}" ] && doc_tests+=("${doc_test}")
    done < <(node scripts/select-ci-tests.mjs --list-doc-tests)
    node --test "${doc_tests[@]}"
    ;;
  extension)
    npm ci
    extension_tests=()
    while IFS= read -r extension_test; do
      [ -n "${extension_test}" ] && extension_tests+=("${extension_test}")
    done < <(node scripts/select-ci-tests.mjs --list-extension-tests)
    node --test "${extension_tests[@]}"
    node tests/manual/extension_smoke.mjs
    node tests/manual/background_bind_test.mjs
    ;;
  edge)
    npm ci
    npm run test:edge:built
    ;;
  rust)
    # Rust behavior is owned by `release-gate.sh rust` in the rust job. This
    # lane keeps the Node/Edge contract tests that read Rust-owned files.
    npm ci
    rust_node_tests=()
    while IFS= read -r rust_node_test; do
      [ -n "${rust_node_test}" ] && rust_node_tests+=("${rust_node_test}")
    done < <(node scripts/select-ci-tests.mjs --list-rust-node-tests)
    if [ "${#rust_node_tests[@]}" -eq 0 ]; then
      printf 'rust CI mode selected no root Node tests\n' >&2
      exit 1
    fi
    node --test "${rust_node_tests[@]}"
    npm run test:edge:built
    ;;
  *)
    printf 'unknown CI test mode: %s\n' "${MODE}" >&2
    exit 2
    ;;
esac
