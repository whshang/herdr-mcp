#!/usr/bin/env bash
set -Eeuo pipefail
set +x

# A5d two-Mac tailnet E2E orchestration (dry-run by default; --execute required).
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

SCRIPT_NAME="$(basename "$0")"
MODE="dry-run" OWNER_HOST="" CANDIDATE_HOST="" REPORT_DIR="${TMPDIR:-/tmp}/herdr-tailnet-e2e"
INSTANCE_PREFIX="a5d" BUILD_PROFILE="release-fast" TRANSFER_PORT="" SKIP_BUILD=0 REMOTE_READ_PATH=""
LOG_FILE="" SUMMARY_FILE="" MATRIX_JSON="" ARTIFACT="" RUN_ID="" RUN_PANE_PREFIX=""
LOCAL_ROOT="" REMOTE_ROOT="" REMOTE_BIN="" LOCAL_INSTANCE="" REMOTE_INSTANCE=""
LOCAL_DEV_ID="" REMOTE_DEV_ID="" LOCAL_SAMPLE_FILE="" XFER_DIR="" LOCAL_HTTP_PID=""
LOCAL_DEVICE_CREATED=0 LOCAL_DEVICE_REVOKED=0 REMOTE_DEVICE_CREATED=0 REMOTE_DEVICE_REVOKED=0
OWNER_BASELINE="" CANDIDATE_BASELINE="" STOP_REASON="" MATRIX_RAN="false" LEFTOVER_PANES_JSON="[]"
LOCAL_CAND_PANE="" REMOTE_CAND_PANE="" LOCAL_LINK_PANE="" REMOTE_LINK_PANE=""
REGISTERED_PANES=()

usage() {
  cat <<EOF
usage: $SCRIPT_NAME [--execute] --owner HOST --candidate HOST [options]
Default mode prints the plan and performs no remote, pairing, or production action.
  --execute               perform the two-host run; never modifies production
  --owner HOST            local enrolled production host that creates pairings
  --candidate HOST        remote hc machine name (e.g. laptop-2)
  --report-dir DIR        local output directory (default: $REPORT_DIR)
  --instance-prefix NAME  safe prefix [a-z0-9][a-z0-9-]{0,11} (default: $INSTANCE_PREFIX)
  --transfer-port PORT    local tailnet HTTP port (default: ephemeral)
  --skip-build            reuse existing target/$BUILD_PROFILE/herdr-mcp binary
  --remote-read-path PATH readable file inside a remote managed/operational root
  -h, --help              show this help
EOF
}

die() { printf 'error: %s\n' "$*" >&2; exit 2; }
sha256_file() { if command -v sha256sum >/dev/null; then sha256sum "$1" | awk '{print $1}'; else shasum -a 256 "$1" | awk '{print $1}'; fi; }

redact() {
  sed -E \
    -e 's#https://[^[:space:]]+/pair[^[:space:]]*#[PAIRING_ADDRESS]#g' \
    -e 's#(HERDR_MCP_TOKEN|HERDR_LINK_TOKEN|HERDR_EDGE_TOKEN)[^[:space:]]+#\1[REDACTED]#g' \
    -e 's#(^|[^a-zA-Z0-9_])(code[=: ]+)[^[:space:]]+#\1\2[REDACTED]#g' \
    -e 's#(Authorization:[[:space:]]*Bearer[[:space:]]+)[^[:space:]]+#\1[REDACTED]#Ig' \
    -e 's#(pair_|devsec_)[0-9a-fA-F]+#\1[REDACTED]#g' \
    -e 's#(dev_)[A-Za-z0-9_-]+#\1[REDACTED]#g' \
    -e 's#(dt1\.)[A-Za-z0-9_.-]+#\1[REDACTED]#g' \
    -e 's#100\.(6[4-9]|[789][0-9]|1[01][0-9]|12[0-7])\.[0-9]{1,3}\.[0-9]{1,3}#[TAILNET_IP]#g'
}

emit() {
  local level="$1"; shift; local line="$*"
  [[ "$level" == plan ]] && line="PLAN $line"
  if [[ "$level" == record ]]; then [[ -n "$LOG_FILE" ]] && printf '%s\n' "$line" | redact >>"$LOG_FILE"
  elif [[ -n "$LOG_FILE" ]]; then printf '%s\n' "$line" | redact | tee -a "$LOG_FILE"
  else printf '%s\n' "$line" | redact; fi
}

validate_and_require() {
  [[ -n "$REPORT_DIR" ]] || die "--report-dir must not be empty"
  [[ "$INSTANCE_PREFIX" =~ ^[a-z0-9][a-z0-9-]{0,11}$ ]] || die "--instance-prefix must match ^[a-z0-9][a-z0-9-]{0,11}$"
  [[ -z "$TRANSFER_PORT" || ( "$TRANSFER_PORT" =~ ^[0-9]+$ && "$TRANSFER_PORT" -ge 1 && "$TRANSFER_PORT" -le 65535 ) ]] || die "invalid --transfer-port"
  if [[ -z "$OWNER_HOST" || -z "$CANDIDATE_HOST" ]]; then
    if [[ "$MODE" == dry-run ]]; then OWNER_HOST="${OWNER_HOST:-owner}"; CANDIDATE_HOST="${CANDIDATE_HOST:-candidate}"
    else die "--owner and --candidate are required"; fi
  fi
  [[ "$OWNER_HOST" =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$ && "$CANDIDATE_HOST" =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$ ]] || die "invalid host name"
  [[ "$OWNER_HOST" != "$CANDIDATE_HOST" ]] || die "owner and candidate must differ"
  local tool
  for tool in hc jq curl python3; do command -v "$tool" >/dev/null || die "required command missing: $tool"; done
  [[ "$SKIP_BUILD" == 1 ]] || command -v cargo >/dev/null || die "required command missing: cargo"
  command -v sha256sum >/dev/null || command -v shasum >/dev/null || die "required command missing: sha256sum or shasum"
}

run_on_host() {
  local host="$1" timeout_s="120" stdin_flag=(); shift
  while [[ "${1:-}" == --timeout || "${1:-}" == --stdin ]]; do
    if [[ "$1" == --timeout ]]; then timeout_s="$2"; shift 2; else stdin_flag=(--stdin); shift; fi
  done
  if [[ "$host" == "$OWNER_HOST" ]]; then "$@"; else hc exec --on "$host" --timeout "$timeout_s" ${stdin_flag[@]+"${stdin_flag[@]}"} "$@"; fi
}

register_pane() {
  local ref="$1" p
  [[ -n "$ref" ]] || return 0
  for p in "${REGISTERED_PANES[@]:-}"; do [[ "$p" == "$ref" ]] && return 0; done
  REGISTERED_PANES+=("$ref")
}

start_pane() {
  local host="$1" role="$2" pane_name="$3" bin_path="$4" root_dir="$5" instance="$6" rt_port="$7"
  local pane_ref="$pane_name" hc_args=(run --json --bg --no-notify --name "$pane_name") sh_body out addr
  if [[ "$host" != "$OWNER_HOST" ]]; then pane_ref="$host/$pane_name"; hc_args+=(--on "$host"); fi
  register_pane "$pane_ref"
  if [[ "$role" == candidate ]]; then
    sh_body='export PATH="$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"; HERDR_MCP_TOKEN="$(cat "$2/runtime.token")" HERDR_MCP_CONFIG_DIR="$2/config" HERDR_MCP_STATE_DIR="$2/state" HERDR_MCP_INSTANCE="$3" HERDR_MCP_RUNTIME_GENERATION="$3" exec "$1" candidate --port "$4"'
  else
    sh_body='export PATH="$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"; HERDR_MCP_TOKEN="$(cat "$2/runtime.token")" HERDR_MCP_CONFIG_DIR="$2/config" HERDR_MCP_STATE_DIR="$2/state" HERDR_MCP_INSTANCE="$3" HERDR_MCP_ENDPOINT="http://127.0.0.1:$4/mcp" HERDR_RUNTIME_CONTROL_DIR="$2/control" HERDR_RUNTIME_CONTROL_PATH="$2/control/runtime-control.json" HERDR_RUNTIME_STATUS_PATH="$2/control/runtime-status.json" HERDR_RUNTIME_GENERATION="$3" exec "$1" link run'
  fi
  out="$(hc "${hc_args[@]}" -- sh -c "$sh_body" sh "$bin_path" "$root_dir" "$instance" "$rt_port")"
  addr="$(printf '%s' "$out" | jq -r '.address // .id // empty' 2>/dev/null || true)"
  if [[ -n "$addr" ]]; then
    [[ "$host" != "$OWNER_HOST" && "$addr" != */* ]] && addr="$host/$addr"
    register_pane "$addr"
  fi
}

stop_panes() {
  local ref
  (($# > 0)) || return 0
  for ref in "$@"; do [[ -n "$ref" ]] && hc kill "$ref" >/dev/null 2>&1 || true; done
  sleep 0.5
  for ref in "$@"; do [[ -n "$ref" ]] && hc rm "$ref" >/dev/null 2>&1 || true; done
}

check_leftover_panes() {
  [[ -n "$RUN_PANE_PREFIX" ]] || return 0
  local host raw item entries=()
  for host in "$OWNER_HOST" "$CANDIDATE_HOST"; do
    raw="$(run_on_host "$host" --timeout 30 hc ls --all --json 2>/dev/null || true)"
    while IFS= read -r item; do [[ -n "$item" ]] && entries+=("$host:$item"); done < <(
      printf '%s' "$raw" | jq -r --arg p "$RUN_PANE_PREFIX" '(.terminals // .)[] | select((.name // "") | startswith($p)) | .address // .name' 2>/dev/null || true
    )
  done
  if ((${#entries[@]} > 0)); then
    LEFTOVER_PANES_JSON="$(printf '%s\n' "${entries[@]}" | sort -u | jq -R . | jq -s .)"
    emit log "cleanup_leftover_panes count=$(printf '%s' "$LEFTOVER_PANES_JSON" | jq 'length') items=$(printf '%s' "$LEFTOVER_PANES_JSON" | jq -c .)"
  else
    LEFTOVER_PANES_JSON="[]"; emit record "cleanup_leftover_panes count=0"
  fi
}

baseline() {
  local host="$1"
  if [[ "$MODE" == dry-run ]]; then
    emit plan "baseline on $host: version, runtime/current, service status, device inventory hash/count, LaunchAgents, tailscale status"
    return 0
  fi
  run_on_host "$host" --stdin --timeout 60 sh -s <<'REMOTE' | redact
set -eu
export PATH="$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
BIN="$HOME/.local/bin/herdr-mcp"; TS="/usr/local/bin/tailscale"; [ -x "$TS" ] || TS="$(command -v tailscale)"
dev_json="$("$BIN" device list 2>/dev/null)"
printf 'version=%s\nruntime_current=%s\nservice=%s\ndevice_count=%s\ndevice_inventory_sha256=%s\nlaunchagents=%s\ntailscale=%s\n' \
  "$("$BIN" --version | head -n 1)" "$(readlink "$HOME/.config/herdr-mcp/runtime/current" || true)" \
  "$("$BIN" service status 2>&1 | jq -c '{ok, healthy, loaded, generation, implementation}' 2>/dev/null || echo error)" \
  "$(printf '%s' "$dev_json" | jq -r 'if .devices then (.devices | length) elif type == "array" then length else "unknown" end')" \
  "$(printf '%s' "$dev_json" | jq -r '[(.devices // .)[] | "\(.device_id // .id // ""):\(.authorization // .status // "")"] | sort | join("\n")' | shasum -a 256 | awk '{print $1}')" \
  "$(ls -1 "$HOME/Library/LaunchAgents" 2>/dev/null | grep -i herdr | sort | paste -sd ',' - || true)" \
  "$("$TS" status --json | jq -c '{BackendState, Online: .Self.Online, UserID: .Self.UserID}')"
REMOTE
}

stop_transfer_server() {
  [[ -n "$LOCAL_HTTP_PID" ]] || return 0
  kill "$LOCAL_HTTP_PID" >/dev/null 2>&1 || true; wait "$LOCAL_HTTP_PID" >/dev/null 2>&1 || true; LOCAL_HTTP_PID=""
}

revoke_isolated_device() {
  local host="$1" instance="$2" bin_path="$3" dev_id="$4" cfg_dir="$5" out rc
  out="$(run_on_host "$host" --timeout 60 env HERDR_MCP_INSTANCE="$instance" \
    "$bin_path" device revoke "$dev_id" --confirm --isolated-config-dir "$cfg_dir" 2>&1)"; rc=$?
  if [[ "$rc" == 0 ]]; then
    emit record "cleanup_revoke host=$host ok=true summary=$(printf '%s' "$out" | jq -c '{mode, local_credential_deleted}' 2>/dev/null || echo ok)"
    return 0
  fi
  emit record "cleanup_revoke host=$host ok=false rc=$rc"; return 1
}

write_summary() {
  local status="$1" reason="$2" baseline_ok="${3:-null}"
  mkdir -p "$REPORT_DIR"
  local jq_args=(--arg status "$status" --arg reason "$reason" --arg mode "$MODE" --arg owner "$OWNER_HOST"
    --arg candidate "$CANDIDATE_HOST" --arg log "$LOG_FILE" --argjson matrix_ran "$MATRIX_RAN"
    --argjson baseline_unchanged "$baseline_ok" --argjson leftover_panes "$LEFTOVER_PANES_JSON")
  local base='{status:$status, reason:$reason, mode:$mode, owner_host:$owner, candidate_host:$candidate, matrix_ran:$matrix_ran, baseline_unchanged:$baseline_unchanged, leftover_panes:$leftover_panes, log:$log, secrets_logged:false'
  if [[ -n "$MATRIX_JSON" && -f "$MATRIX_JSON" ]]; then jq "${jq_args[@]}" "$base, results:.}" "$MATRIX_JSON" >"$SUMMARY_FILE"
  else jq -n "${jq_args[@]}" "$base}" >"$SUMMARY_FILE"; fi
}

cleanup() {
  local exit_code=$? baseline_ok="null" after_owner after_cand
  set +e
  if [[ "$MODE" == execute ]]; then
    emit record "cleanup_start"
    stop_transfer_server
    ((${#REGISTERED_PANES[@]} > 0)) && stop_panes "${REGISTERED_PANES[@]}"
    if [[ "$REMOTE_DEVICE_CREATED" == 1 && "$REMOTE_DEVICE_REVOKED" == 0 && -n "$REMOTE_ROOT" && -n "$REMOTE_DEV_ID" && -n "$REMOTE_BIN" ]]; then
      revoke_isolated_device "$CANDIDATE_HOST" "$REMOTE_INSTANCE" "$REMOTE_BIN" "$REMOTE_DEV_ID" "$REMOTE_ROOT/config" && REMOTE_DEVICE_REVOKED=1 || exit_code=1
    fi
    if [[ "$LOCAL_DEVICE_CREATED" == 1 && "$LOCAL_DEVICE_REVOKED" == 0 && -n "$LOCAL_ROOT" && -n "$LOCAL_DEV_ID" && -n "$ARTIFACT" ]]; then
      revoke_isolated_device "$OWNER_HOST" "$LOCAL_INSTANCE" "$ARTIFACT" "$LOCAL_DEV_ID" "$LOCAL_ROOT/config" && LOCAL_DEVICE_REVOKED=1 || exit_code=1
    fi
    rm -rf ${LOCAL_SAMPLE_FILE:+"$LOCAL_SAMPLE_FILE"} ${XFER_DIR:+"$XFER_DIR"} ${LOCAL_ROOT:+"$LOCAL_ROOT"} >/dev/null 2>&1 || true
    [[ -n "$REMOTE_ROOT" ]] && run_on_host "$CANDIDATE_HOST" --timeout 30 rm -rf "$REMOTE_ROOT" >/dev/null 2>&1 || true
    check_leftover_panes
    if [[ -n "$OWNER_BASELINE" && -n "$CANDIDATE_BASELINE" ]]; then
      after_owner="$(baseline "$OWNER_HOST" 2>/dev/null || true)"; after_cand="$(baseline "$CANDIDATE_HOST" 2>/dev/null || true)"
      emit record "owner_baseline_after:"; emit record "$after_owner"
      emit record "candidate_baseline_after:"; emit record "$after_cand"
      baseline_ok="true"
      [[ "$after_owner" == "$OWNER_BASELINE" ]] || { baseline_ok="false"; exit_code=1; STOP_REASON="${STOP_REASON:-production owner baseline changed}"; emit log "error: production owner baseline changed"; }
      [[ "$after_cand" == "$CANDIDATE_BASELINE" ]] || { baseline_ok="false"; exit_code=1; STOP_REASON="${STOP_REASON:-production candidate baseline changed}"; emit log "error: production candidate baseline changed"; }
    fi
    emit record "cleanup_end"
  fi
  if [[ -n "$SUMMARY_FILE" ]]; then
    local final_status=passed; [[ "$MODE" == dry-run ]] && final_status=dry-run; [[ "$exit_code" == 0 ]] || final_status=failed
    write_summary "$final_status" "${STOP_REASON:-completed}" "$baseline_ok"
  fi
  exit "$exit_code"
}

build_once() {
  ARTIFACT="$PWD/target/$BUILD_PROFILE/herdr-mcp"
  if [[ "$MODE" == dry-run ]]; then
    emit plan "TMPDIR=/tmp/a5r ~/.local/bin/cargo-slot cargo build --profile $BUILD_PROFILE --bin herdr-mcp -j4 && shasum -a 256 target/$BUILD_PROFILE/herdr-mcp"
    return
  fi
  if [[ "$SKIP_BUILD" == 0 || ! -x "$ARTIFACT" ]]; then
    mkdir -p /tmp/a5r
    local slot=(); [[ -x "$HOME/.local/bin/cargo-slot" ]] && slot=("$HOME/.local/bin/cargo-slot")
    TMPDIR=/tmp/a5r ${slot[@]+"${slot[@]}"} cargo build --profile "$BUILD_PROFILE" --bin herdr-mcp -j4
  fi
  [[ -x "$ARTIFACT" ]] || die "build artifact missing: $ARTIFACT"
  emit log "candidate_sha256=$(sha256_file "$ARTIFACT")"
  local probe_out
  probe_out="$(HERDR_MCP_INSTANCE="${INSTANCE_PREFIX}-probe" HERDR_MCP_CONFIG_DIR="/tmp/${INSTANCE_PREFIX}-nonexistent-$$" "$ARTIFACT" link run 2>&1 || true)"
  if ! grep -Eq 'edge\.device_id|isolated config|refusing to run Link for named instance' <<<"$probe_out"; then
    STOP_REASON="candidate binary does not enforce named-instance isolated Link startup"; emit log "stop: $STOP_REASON"; return 1
  fi
}

transfer_once() {
  local owner_ip="$1" port="$2" name local_hash remote_hash xfer_stats
  name="$(basename "$ARTIFACT")"
  if [[ "$MODE" == dry-run ]]; then
    emit plan "create isolated temp root on $CANDIDATE_HOST (mode 0700 verified); serve $name.gz on <owner-tailnet-ip>:$port; download, stop server, verify equal sha256"
    return
  fi
  REMOTE_ROOT="$(run_on_host "$CANDIDATE_HOST" --timeout 30 sh -c 'set -eu; d="$(mktemp -d /tmp/herdr-a5d.XXXXXX)"; chmod 700 "$d"; mkdir -m 700 "$d/config" "$d/state" "$d/control"; python3 -c "import os,sys; assert (os.stat(sys.argv[1]).st_mode & 0o777) == 0o700" "$d"; printf "%s\n" "$d"')"
  [[ "$REMOTE_ROOT" == /tmp/herdr-a5d.* ]] || die "failed to create mode-0700 remote temp root"
  REMOTE_BIN="$REMOTE_ROOT/herdr-mcp"
  XFER_DIR="$(mktemp -d /tmp/herdr-a5d-xfer.XXXXXX)"; chmod 700 "$XFER_DIR"
  gzip -c "$ARTIFACT" >"$XFER_DIR/$name.gz"
  python3 -m http.server "$port" --bind "$owner_ip" --directory "$XFER_DIR" >/dev/null 2>&1 &
  LOCAL_HTTP_PID=$!; sleep 0.5
  kill -0 "$LOCAL_HTTP_PID" 2>/dev/null || die "temporary HTTP transfer server failed to start"
  xfer_stats="$(run_on_host "$CANDIDATE_HOST" --timeout 480 sh -c 'set -eu; s="$(curl --noproxy "*" --fail --silent --show-error -w "bytes=%{size_download} time=%{time_total}s speed=%{speed_download}B/s" "$1" -o "$2.gz")"; gunzip -f "$2.gz"; printf "%s\n" "$s"' sh "http://$owner_ip:$port/$name.gz" "$REMOTE_BIN")"
  stop_transfer_server; rm -rf "$XFER_DIR"; XFER_DIR=""
  emit log "transfer_stats=$xfer_stats"
  local_hash="$(sha256_file "$ARTIFACT")"
  remote_hash="$(run_on_host "$CANDIDATE_HOST" --timeout 30 sh -c 'if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi' sh "$REMOTE_BIN" | awk '{print $1}')"
  [[ "$local_hash" == "$remote_hash" ]] || die "candidate SHA-256 mismatch (local=$local_hash remote=$remote_hash)"
  run_on_host "$CANDIDATE_HOST" --timeout 30 chmod 700 "$REMOTE_BIN"
  emit log "transfer_sha256_verified=$remote_hash"
}

pair_and_connect_host() {
  local target_host="$1" instance="$2" isolated_dir="$3" bin_path="$4"
  local pair_output pairing_address pairing_code connect_output mode_val svc_ready link_ready link_rec dev_id
  if [[ "$MODE" == dry-run ]]; then
    emit plan "production worker pair on $OWNER_HOST for $target_host ($instance); feed verification input on stdin to isolated worker connect ($isolated_dir)"
    return
  fi
  pair_output="$(LANG=C LC_ALL=C "$HOME/.local/bin/herdr-mcp" worker pair --ttl-seconds 600 --name "$instance")"
  pairing_address="$(printf '%s\n' "$pair_output" | sed -nE 's/^[[:space:]]*herdr-mcp worker connect "([^"]+)"$/\1/p' | head -n 1)"
  pairing_code="$(printf '%s\n' "$pair_output" | sed -nE 's/.*(Verification code|验证码|確認コード):[[:space:]]*([0-9]{3})[[:space:]]*([0-9]{3}).*/\2\3/p' | head -n 1)"
  unset pair_output
  [[ "$pairing_address" == https://* ]] || die "worker pair did not return a pairing address"
  [[ "$pairing_code" =~ ^[0-9]{6}$ ]] || die "worker pair did not return a six-digit code"
  connect_output="$(printf '%s\n' "$pairing_code" | run_on_host "$target_host" --stdin --timeout 120 \
    env HERDR_MCP_INSTANCE="$instance" "$bin_path" worker connect "$pairing_address" --name "$instance" --isolated-config-dir "$isolated_dir")"
  unset pairing_address pairing_code
  dev_id="$(run_on_host "$target_host" --timeout 30 jq -r '.edge.device_id // empty' "$isolated_dir/config.json")"
  if [[ -n "$dev_id" ]]; then
    if [[ "$target_host" == "$OWNER_HOST" ]]; then LOCAL_DEV_ID="$dev_id"; LOCAL_DEVICE_CREATED=1; else REMOTE_DEV_ID="$dev_id"; REMOTE_DEVICE_CREATED=1; fi
  fi
  IFS=$'\t' read -r mode_val svc_ready link_ready link_rec <<<"$(printf '%s' "$connect_output" | jq -r '[.mode // "none", .service_ready, .link_ready, .link_reconciled] | @tsv')"
  [[ -n "$dev_id" ]] || die "missing edge.device_id after isolated connect on $target_host"
  [[ "$mode_val" == "isolated" && "$svc_ready" == "false" && "$link_ready" == "false" && "$link_rec" == "false" ]] \
    || die "unexpected isolated connect flags on $target_host: mode=$mode_val service_ready=$svc_ready link_ready=$link_ready link_reconciled=$link_rec"
  emit log "isolated_connect_ok host=$target_host mode=$mode_val service_ready=$svc_ready link_ready=$link_ready link_reconciled=$link_rec"
}

configure_isolated_host() {
  local target_host="$1" root_dir="$2" rt_port="$3" tn_port="$4" tn_ip="$5" token
  run_on_host "$target_host" --timeout 30 python3 -c '
import json, os, sys
cfg, rtp, tnp, ip = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
with open(cfg, encoding="utf-8") as f: data = json.load(f)
data.update(runtime={"port": rtp, "backend": "tui"}, tailnet={"enabled": True, "port": tnp, "bind_address": ip})
tmp = cfg + ".tmp-a5d"
with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w", encoding="utf-8") as f:
    json.dump(data, f, indent=2); f.write("\n"); f.flush(); os.fsync(f.fileno())
os.replace(tmp, cfg)
' "$root_dir/config/config.json" "$rt_port" "$tn_port" "$tn_ip"
  token="$(python3 -c 'import secrets; print(secrets.token_hex(24))')"
  printf '%s' "$token" | run_on_host "$target_host" --stdin --timeout 30 sh -c 'umask 077; cat > "$1/runtime.token"' sh "$root_dir"
  unset token
}

wait_health_listening() {
  local target_host="$1" rt_port="$2" want_rev="$3" timeout_s="${4:-60}"
  local deadline=$((SECONDS + timeout_s)) health state="none" rev_init="false"
  while ((SECONDS < deadline)); do
    health="$(run_on_host "$target_host" --timeout 15 curl --noproxy '*' --silent --max-time 3 "http://127.0.0.1:$rt_port/health" 2>/dev/null || true)"
    if [[ -n "$health" ]]; then
      IFS=$'\t' read -r state rev_init <<<"$(printf '%s' "$health" | jq -r '[.tailnet.state // "none", .tailnet.revocation_initialized // false] | @tsv' 2>/dev/null || printf 'none\tfalse')"
      if [[ "$state" == "listening" && ( "$want_rev" == "any" || ( "$want_rev" == "true" && "$rev_init" == "true" ) ) ]]; then
        printf '%s' "$health" | jq -c '{ok, runtime_generation, tailnet: {enabled: .tailnet.enabled, state: .tailnet.state, revocation_initialized: .tailnet.revocation_initialized, revocation_seq: .tailnet.revocation_seq}}'
        return 0
      fi
    fi
    sleep 1
  done
  emit log "health_timeout host=$target_host want_rev=$want_rev last_state=${state:-none} last_rev_init=${rev_init:-false}"
  die "timed out waiting for $target_host candidate health (want_rev=$want_rev)"
}

discover_remote_read_file() {
  [[ -n "$REMOTE_READ_PATH" ]] && { printf '%s\n' "$REMOTE_READ_PATH"; return 0; }
  run_on_host "$CANDIDATE_HOST" --stdin --timeout 30 python3 - <<'PY'
import json, os, subprocess
env = dict(os.environ, PATH=f"{os.path.expanduser('~')}/.local/bin:/opt/homebrew/bin:/usr/local/bin:" + os.environ.get("PATH", ""))
panes = json.loads(subprocess.run(["herdr", "pane", "list"], capture_output=True, text=True, env=env, timeout=15).stdout).get("result", {}).get("panes", [])
pref = ("CLAUDE.md", "README.md", "Cargo.toml", "package.json", ".gitignore")
for cwd in (p.get("cwd") or "" for p in panes):
    if not cwd or any(x in cwd for x in ("/Documents", "/Desktop", "/Downloads")) or not os.path.isdir(cwd): continue
    for name in list(pref) + sorted(os.listdir(cwd)):
        cand = os.path.join(cwd, name)
        if os.path.isfile(cand) and not os.path.islink(cand) and 0 < os.path.getsize(cand) <= (1 << 20 if name in pref else 65536):
            print(cand); raise SystemExit(0)
raise SystemExit("no readable non-TCC file found in remote TUI pane cwds")
PY
}

e2e_py() {
  python3 - "$@" <<'PY'
import concurrent.futures, json, math, os, re, subprocess, sys, time, urllib.error, urllib.request

def raw_probe(ip, port, tag):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {}}).encode()
    req = urllib.request.Request(f"http://{ip}:{port}/mcp", data=body, method="POST",
        headers={"Content-Type": "application/json", "Host": f"{ip}:{port}", "Authorization": f"Bearer {tag}"})
    try:
        with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=5) as r: raw, st = r.read().decode("utf-8", "replace"), r.status
    except urllib.error.HTTPError as e: raw, st = e.read().decode("utf-8", "replace"), e.code
    except Exception as e: return {"http_status": 0, "error_code": type(e).__name__}
    try: code = json.loads(raw).get("error", {}).get("data", {}).get("code")
    except Exception: code = None
    return {"http_status": st, "error_code": code}

def make_read_req(req_id, dev, path):
    return json.dumps({"jsonrpc": "2.0", "id": req_id, "method": "tools/call",
        "params": {"name": "herdr_fs_read", "arguments": {"device": dev, "path": path}}})

def parse_mcp_response(line, expected_mode=None, must_contain=None):
    fail = lambda tr, err, ds=None: {"ok": False, "transport": tr, "error": err, "delivery_state": ds}
    if not line: return fail("none", "empty_response", "unknown")
    try: resp = json.loads(line)
    except Exception: return fail("none", "invalid_json", "unknown")
    if not isinstance(resp, dict): return fail("none", "invalid_json", "unknown")
    if resp.get("error") is not None:
        err = resp["error"] if isinstance(resp["error"], dict) else {}
        data = err.get("data") if isinstance(err.get("data"), dict) else {}
        return fail("error", data.get("code") or str(err.get("code")), data.get("delivery_state"))
    res = resp.get("result") if isinstance(resp.get("result"), dict) else {}
    tr = res.get("transport") or "edge"
    content = res.get("content") if isinstance(res.get("content"), list) else []
    text = content[0].get("text") if content and isinstance(content[0], dict) else ""
    try: inner = json.loads(text)
    except Exception: return fail(tr, "tool_error" if res.get("isError") else "non_json_tool_text")
    d = inner if isinstance(inner, dict) else {}
    if res.get("isError"): return fail(tr, d.get("code") or d.get("reason") or d.get("error") or "tool_error", d.get("delivery_state"))
    if d.get("ok") is not True: return fail(tr, d.get("reason") or d.get("code") or d.get("error") or "inner_not_ok", d.get("delivery_state"))
    body = d.get("content")
    if not isinstance(body, str) or not body or (must_contain and must_contain not in body): return fail(tr, "empty_or_mismatched_content")
    if expected_mode == "tailnet" and tr != "tailnet": return fail(tr, f"expected_tailnet_got_{tr}")
    if expected_mode == "edge" and tr == "tailnet": return fail(tr, "expected_edge_got_tailnet")
    return {"ok": True, "transport": tr, "error": None, "delivery_state": None}

def build_env(root, instance, mode="tailnet"):
    e = dict(os.environ, HERDR_MCP_CONFIG_DIR=os.path.join(root, "config"), HERDR_MCP_STATE_DIR=os.path.join(root, "state"),
             HERDR_MCP_INSTANCE=instance, HERDR_MCP_RUNTIME_GENERATION=instance)
    if mode == "edge": e["HERDR_TAILSCALE_LOCALAPI_URL"] = "http://127.0.0.1:1"
    else: e.pop("HERDR_TAILSCALE_LOCALAPI_URL", None)
    return e

class ShimClient:
    def __init__(self, bin_path, env, expected_mode="tailnet"):
        self.expected_mode, self.next_id = expected_mode, 1
        self.proc = subprocess.Popen([bin_path, "mcp-stdio"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, bufsize=1, env=env)
    def __enter__(self): return self
    def __exit__(self, *_): self.close()
    def call_read(self, dev, path, expected_mode=None):
        req_id = self.next_id; self.next_id += 1; t0 = time.perf_counter()
        self.proc.stdin.write(make_read_req(req_id, dev, path) + "\n"); self.proc.stdin.flush()
        mode = self.expected_mode if expected_mode is None else expected_mode
        parsed = parse_mcp_response(self.proc.stdout.readline().strip(), None if mode == "any" else mode)
        parsed["ms"] = (time.perf_counter() - t0) * 1000.0
        return parsed
    def close(self):
        try: self.proc.stdin and self.proc.stdin.close()
        except Exception: pass
        try: self.proc.wait(timeout=5)
        except Exception: self.proc.kill()

def summarize(samples):
    total, ok_s = len(samples), [s for s in samples if s["ok"]]
    lats, transports, errors = sorted(s["ms"] for s in ok_s), {}, {}
    for s in samples:
        transports[s["transport"]] = transports.get(s["transport"], 0) + 1
        if not s["ok"]: errors[s["error"] or "unknown"] = errors.get(s["error"] or "unknown", 0) + 1
    pct = lambda v, p: round(v[min(len(v) - 1, max(0, math.ceil(p / 100.0 * len(v)) - 1))], 2) if v else None
    return {"total": total, "ok": len(ok_s), "success_rate": round(len(ok_s) / total, 4) if total else 0.0,
            "p50_ms": pct(lats, 50), "p95_ms": pct(lats, 95), "max_ms": round(max(lats), 2) if lats else None,
            "transports": transports, "errors": errors}

def poll_tailnet_read(bin_path, root, inst, dev, path, attempts):
    last = {"ok": False, "transport": "none", "ms": 0.0, "error": "no_attempt"}
    for _ in range(attempts):
        with ShimClient(bin_path, build_env(root, inst, "tailnet"), "tailnet") as c:
            r = c.call_read(dev, path)
            last = {"ok": r["ok"], "transport": r["transport"], "ms": round(r["ms"], 2), "error": r["error"]}
            if last["ok"] and last["transport"] == "tailnet": return True, last
        time.sleep(2)
    return False, last

def cmd_matrix(args):
    bin_path, lroot, linst, rdev, rpath, out_path, rip, chost, rbin, rroot, rinst, ldev, lsample = args
    mk = lambda mode: ShimClient(bin_path, build_env(lroot, linst, mode), mode)
    ok, last = poll_tailnet_read(bin_path, lroot, linst, rdev, rpath, 15)
    results = {"smoke_owner_to_candidate": {"passed": ok, "transport": last["transport"], "ms": last["ms"], "error": last["error"]}}
    if not ok:
        with open(out_path, "w", encoding="utf-8") as f: json.dump(results, f, indent=2)
        raise SystemExit("smoke_owner_to_candidate failed")
    t0 = time.perf_counter()
    bp = subprocess.run(["hc", "exec", "--on", chost, "--stdin", "--timeout", "45", "env",
        f"HERDR_MCP_CONFIG_DIR={os.path.join(rroot, 'config')}", f"HERDR_MCP_STATE_DIR={os.path.join(rroot, 'state')}",
        f"HERDR_MCP_INSTANCE={rinst}", f"HERDR_MCP_RUNTIME_GENERATION={rinst}", rbin, "mcp-stdio"],
        input=make_read_req(1, ldev, lsample) + "\n", capture_output=True, text=True)
    b = parse_mcp_response(bp.stdout.strip().splitlines()[0] if bp.stdout.strip() else "", "tailnet", must_contain="a5d-bidir-ok")
    results["smoke_candidate_to_owner"] = {"ok": b["ok"], "transport": b["transport"], "ms": round((time.perf_counter() - t0) * 1000.0, 2), "reason": b["error"]}
    ts_bin = "/usr/local/bin/tailscale" if os.path.exists("/usr/local/bin/tailscale") else "tailscale"
    pp = subprocess.run([ts_bin, "ping", "--c", "5", rip], capture_output=True, text=True, timeout=30)
    direct, derps, rtts = 0, set(), []
    for ln in (pp.stdout + "\n" + pp.stderr).splitlines():
        m = re.search(r"in\s+([0-9]+(?:\.[0-9]+)?)ms", ln)
        if m: rtts.append(float(m.group(1)))
        md = re.search(r"via DERP\(([^)]+)\)", ln)
        if md: derps.add(md.group(1))
        elif "pong from" in ln and "via DERP" not in ln: direct += 1
    results["tailscale_ping"] = {"path_kind": "direct" if direct else ("DERP" if derps else "unknown"), "direct_pongs": direct,
        "derp_regions": sorted(derps), "pongs": len(rtts), "min_ms": round(min(rtts), 2) if rtts else None, "max_ms": round(max(rtts), 2) if rtts else None}
    cold = {"edge": [], "tailnet": []}
    for _ in range(10):
        for mode in ("edge", "tailnet"):
            t0 = time.perf_counter()
            with mk(mode) as c: r = c.call_read(rdev, rpath); r["ms"] = (time.perf_counter() - t0) * 1000.0; cold[mode].append(r)
    results["cold_10"] = {m: summarize(cold[m]) for m in ("edge", "tailnet")}
    warm = {"edge": [], "tailnet": []}
    with mk("edge") as ce, mk("tailnet") as ct:
        ce.call_read(rdev, rpath); ct.call_read(rdev, rpath)
        for _ in range(5):
            for _ in range(20): warm["edge"].append(ce.call_read(rdev, rpath))
            for _ in range(20): warm["tailnet"].append(ct.call_read(rdev, rpath))
    results["warm_100"] = {m: summarize(warm[m]) for m in ("edge", "tailnet")}
    def run_conc(mode, w, rounds):
        clients, samples = [mk(mode) for _ in range(w)], []
        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=w) as ex:
                list(ex.map(lambda cl: cl.call_read(rdev, rpath), clients))
                for _ in range(rounds): samples.extend(f.result() for f in [ex.submit(cl.call_read, rdev, rpath) for cl in clients])
        finally:
            for cl in clients: cl.close()
        return summarize(samples)
    results["concurrency"] = {f"c{w}_x50": {m: run_conc(m, w, 50) for m in ("edge", "tailnet")} for w in (1, 4, 8)}
    with open(out_path, "w", encoding="utf-8") as f: json.dump(results, f, indent=2)
    print("MATRIX_BENCH_DONE")

def cmd_revocation(args):
    bin_path, lroot, linst, rdev, rpath, rip, rtn_port, chost, rbin, rcfg, rinst = args
    env = build_env(lroot, linst, "tailnet")
    out = {"pre_revoke_cached_call": None, "isolated_revoke": None, "polls": [], "enforced": False, "enforced_elapsed_s": None}
    with ShimClient(bin_path, env, "any") as c:
        pre = c.call_read(rdev, rpath, expected_mode="any")
        out["pre_revoke_cached_call"] = {"ok": pre["ok"], "delivery_state": pre["delivery_state"], "code": pre["error"], "transport": pre["transport"]}
        if not (pre["ok"] and pre["transport"] == "tailnet"): print(json.dumps(out)); return
        rp_rev = subprocess.run(["hc", "exec", "--on", chost, "--timeout", "60", "env", f"HERDR_MCP_INSTANCE={rinst}",
            rbin, "device", "revoke", rdev, "--confirm", "--isolated-config-dir", rcfg], capture_output=True, text=True)
        try: payload = json.loads(rp_rev.stdout.strip()) if rp_rev.returncode == 0 else None
        except Exception: payload = None
        if not isinstance(payload, dict): out["isolated_revoke"] = {"ok": False, "exit_code": rp_rev.returncode}; print(json.dumps(out)); return
        out["isolated_revoke"] = {"ok": True, "mode": payload.get("mode"), "local_credential_deleted": payload.get("local_credential_deleted")}
        t_rev, last_shim, confirmed = time.monotonic(), time.monotonic() - 2.0, 0
        for idx in range(31):
            elapsed = round(time.monotonic() - t_rev, 1)
            rp = raw_probe(rip, rtn_port, f"probe-rev-{idx}")
            entry = {"elapsed_s": elapsed, "direct_http_status": rp["http_status"], "direct_error_code": rp["error_code"],
                     "resident_shim_checked": False, "resident_shim_ok": None, "resident_shim_code": None, "resident_shim_delivery_state": None}
            direct_enf = (rp["http_status"], rp["error_code"]) in ((403, "device_revoked"), (503, "tailnet_revocation_sync_unavailable"))
            if (time.monotonic() - last_shim >= 27.0) or direct_enf:
                sr = c.call_read(rdev, rpath, expected_mode="any"); last_shim = time.monotonic()
                entry.update(resident_shim_checked=True, resident_shim_ok=sr["ok"], resident_shim_code=sr["error"], resident_shim_delivery_state=sr["delivery_state"])
                if sr.get("delivery_state") == "unknown": out["polls"].append(entry); out["aborted_uncertain"] = True; break
            out["polls"].append(entry)
            if direct_enf:
                if out["enforced_elapsed_s"] is None:
                    out["enforced_elapsed_s"], out["enforcement_mode"] = elapsed, ("device_revoked_403" if rp["http_status"] == 403 else "snapshot_ttl_fail_closed_503")
                if entry["resident_shim_checked"] and entry["resident_shim_ok"] is False:
                    confirmed += 1
                    if confirmed >= 2: out["enforced"] = True; break
            if elapsed >= 300.0: break
            time.sleep(10)
        if out["enforced"]:
            with ShimClient(bin_path, env, "any") as fc: fr = fc.call_read(rdev, rpath, expected_mode="any")
            out["fresh_caller_post_revoke"] = {"ok": fr["ok"], "code": fr["error"], "transport": fr["transport"]}
            if fr["ok"]: out["enforced"] = False
    print(json.dumps(out))

sub = sys.argv[1]
if sub == "raw-probe": print(json.dumps(raw_probe(*sys.argv[2:5])))
elif sub == "matrix": cmd_matrix(sys.argv[2:])
elif sub == "recovery-call": print(json.dumps(poll_tailnet_read(*sys.argv[2:7], 10)[1]))
elif sub == "revocation": cmd_revocation(sys.argv[2:])
else: raise SystemExit(f"unknown subcommand: {sub}")
PY
}

run_restart_and_revocation_checks() {
  local remote_ip="$1" remote_tn_port="$2" remote_rt_port="$3" remote_read_file="$4"
  local pre_health floor_exists restarted_health probe_503 recovered_health recovery_json pre_revoke_probe revoke_json tmp_m
  pre_health="$(run_on_host "$CANDIDATE_HOST" --timeout 15 curl --noproxy '*' --silent --max-time 3 "http://127.0.0.1:$remote_rt_port/health" | jq -c '. // {}' 2>/dev/null || echo '{}')"
  floor_exists="$(run_on_host "$CANDIDATE_HOST" --timeout 15 sh -c 'test -f "$1/tailnet-revocation-floor.json" && echo true || echo false' sh "$REMOTE_ROOT/state")"
  emit log "pre_restart revocation_seq=$(printf '%s' "$pre_health" | jq -r '.tailnet.revocation_seq // 0') floor_file_present=$floor_exists"
  stop_panes "$CANDIDATE_HOST/$REMOTE_LINK_PANE" "$CANDIDATE_HOST/$REMOTE_CAND_PANE"; sleep 1
  start_pane "$CANDIDATE_HOST" candidate "$REMOTE_CAND_PANE" "$REMOTE_BIN" "$REMOTE_ROOT" "$REMOTE_INSTANCE" "$remote_rt_port"
  restarted_health="$(wait_health_listening "$CANDIDATE_HOST" "$remote_rt_port" "any" 45)"
  emit log "post_restart_no_link health=$restarted_health"
  probe_503="$(e2e_py raw-probe "$remote_ip" "$remote_tn_port" "probe-restart-503")"
  emit log "restart_barrier_probe=$(printf '%s' "$probe_503" | jq -c .)"
  start_pane "$CANDIDATE_HOST" link "$REMOTE_LINK_PANE" "$REMOTE_BIN" "$REMOTE_ROOT" "$REMOTE_INSTANCE" "$remote_rt_port"
  recovered_health="$(wait_health_listening "$CANDIDATE_HOST" "$remote_rt_port" "true" 60)"
  emit log "post_restart_with_link health=$recovered_health"
  recovery_json="$(e2e_py recovery-call "$ARTIFACT" "$LOCAL_ROOT" "$LOCAL_INSTANCE" "$REMOTE_DEV_ID" "$remote_read_file")"
  emit log "restart_recovery_call=$recovery_json"
  pre_revoke_probe="$(e2e_py raw-probe "$remote_ip" "$remote_tn_port" "probe-pre-revoke")"
  emit log "pre_revoke_raw_probe=$pre_revoke_probe"
  revoke_json="$(e2e_py revocation "$ARTIFACT" "$LOCAL_ROOT" "$LOCAL_INSTANCE" \
    "$REMOTE_DEV_ID" "$remote_read_file" "$remote_ip" "$remote_tn_port" "$CANDIDATE_HOST" "$REMOTE_BIN" "$REMOTE_ROOT/config" "$REMOTE_INSTANCE")"
  if [[ "$(printf '%s' "$revoke_json" | jq -r '.isolated_revoke.ok // false')" == "true" ]]; then REMOTE_DEVICE_REVOKED=1; fi
  emit log "revocation_check=$(printf '%s' "$revoke_json" | jq -c '{pre_revoke_cached_call, isolated_revoke, enforced, enforced_elapsed_s, poll_count: (.polls | length), last_poll: .polls[-1]}')"
  tmp_m="$MATRIX_JSON.tmp"
  jq --argjson pre "$pre_health" --argjson floor "$floor_exists" --argjson rst "$restarted_health" \
    --argjson p503 "$probe_503" --argjson rec_h "$recovered_health" --argjson rec_c "$recovery_json" \
    --argjson pre_p "$pre_revoke_probe" --argjson rev "$revoke_json" \
    '. + {
      restart_503_recovery: {
        pre_restart_revocation_seq: ($pre.tailnet.revocation_seq // 0), floor_file_present: $floor,
        post_restart_no_link_revocation_initialized: ($rst.tailnet.revocation_initialized // null),
        barrier_http_status: $p503.http_status, barrier_error_code: $p503.error_code,
        post_restart_with_link_revocation_seq: ($rec_h.tailnet.revocation_seq // 0), recovery_call: $rec_c,
        passed: (($rst.tailnet.revocation_initialized == false) and $p503.http_status == 503 and $p503.error_code == "tailnet_revocation_sync_unavailable" and $rec_c.ok == true and $rec_c.transport == "tailnet")
      },
      revocation_within_5min: ($rev + {pre_revoke_raw_probe: $pre_p}),
      tailnet_down_listener_stop: {
        status: "SKIPPED",
        reason: "Cannot safely run system-wide `tailscale down` on live user Macs: Tailscale is shared with live remote hc machines and SSH fallback routing, so toggling it risks severing hc control and disrupting user traffic."
      }
    }' "$MATRIX_JSON" >"$tmp_m"
  mv "$tmp_m" "$MATRIX_JSON"
}

main() {
  while (($#)); do
    case "$1" in
      --execute) MODE=execute ;;
      --owner) shift; OWNER_HOST="${1:-}" ;;
      --candidate) shift; CANDIDATE_HOST="${1:-}" ;;
      --report-dir) shift; REPORT_DIR="${1:-}" ;;
      --instance-prefix) shift; INSTANCE_PREFIX="${1:-}" ;;
      --transfer-port) shift; TRANSFER_PORT="${1:-}" ;;
      --skip-build) SKIP_BUILD=1 ;;
      --remote-read-path) shift; REMOTE_READ_PATH="${1:-}" ;;
      -h|--help) usage; exit 0 ;;
      *) die "unknown option: $1" ;;
    esac
    shift
  done

  validate_and_require
  mkdir -p "$REPORT_DIR"
  LOG_FILE="$REPORT_DIR/tailnet-two-host.log"; SUMMARY_FILE="$REPORT_DIR/tailnet-two-host.json"; MATRIX_JSON="$REPORT_DIR/tailnet-two-host-matrix.json"
  : >"$LOG_FILE"; rm -f "$MATRIX_JSON"
  trap cleanup EXIT

  build_once || return 1
  if [[ "$MODE" == dry-run ]]; then
    baseline "$OWNER_HOST"; baseline "$CANDIDATE_HOST"
    transfer_once '<owner-tailnet-ip>' "${TRANSFER_PORT:-<ephemeral>}"
    pair_and_connect_host "$OWNER_HOST" "$INSTANCE_PREFIX-local-<rand>" '<local-isolated-config>' "$ARTIFACT"
    pair_and_connect_host "$CANDIDATE_HOST" "$INSTANCE_PREFIX-mba-<rand>" '<remote-isolated-config>' '<remote-root>/herdr-mcp'
    emit plan "start isolated candidates & foreground link run in run-scoped panes; verify /health, revocation_initialized=true, bidirectional smoke (transport=tailnet)"
    emit plan "run tailscale ping (direct vs DERP) + Edge/Tailnet matrix: cold=10, warm=100, concurrency=1/4/8x50"
    emit plan "test restart 503 barrier (tailnet_revocation_sync_unavailable) -> Link recovery -> 200 transport=tailnet"
    emit plan "test isolated revoke -> poll refusal every 10s up to 5 min (403 device_revoked + resident & fresh shim refusal); mark tailscale down SKIPPED"
    emit plan "cleanup: stop transfer server & run-registered panes, isolated revoke devices, remove temp roots, read-only leftover check, production baseline diff"
    STOP_REASON="dry-run only; no remote or production action"; return 0
  fi

  local owner_ip candidate_ip xfer_port remote_read_file local_rt_port local_tn_port remote_rt_port remote_tn_port bidir_ok restart_ok revoke_ok
  local ts_ip_sh='TS=/usr/local/bin/tailscale; [ -x "$TS" ] || TS="$(command -v tailscale)"; "$TS" ip -4 | tail -n 1'
  owner_ip="$(run_on_host "$OWNER_HOST" --timeout 30 sh -c "$ts_ip_sh")"
  candidate_ip="$(run_on_host "$CANDIDATE_HOST" --timeout 30 sh -c "$ts_ip_sh")"
  [[ "$owner_ip" =~ ^100\.(6[4-9]|[789][0-9]|1[01][0-9]|12[0-7])\. ]] || die "owner has no valid 100.64.0.0/10 address"
  [[ "$candidate_ip" =~ ^100\.(6[4-9]|[789][0-9]|1[01][0-9]|12[0-7])\. ]] || die "candidate has no valid 100.64.0.0/10 address"

  OWNER_BASELINE="$(baseline "$OWNER_HOST")"; CANDIDATE_BASELINE="$(baseline "$CANDIDATE_HOST")"
  emit record "owner_baseline_before:"; emit record "$OWNER_BASELINE"
  emit record "candidate_baseline_before:"; emit record "$CANDIDATE_BASELINE"

  xfer_port="${TRANSFER_PORT:-$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')}"
  transfer_once "$owner_ip" "$xfer_port"

  LOCAL_ROOT="$(mktemp -d /tmp/herdr-a5d.XXXXXX)"; chmod 700 "$LOCAL_ROOT"
  mkdir -m 700 "$LOCAL_ROOT/config" "$LOCAL_ROOT/state" "$LOCAL_ROOT/control"
  python3 -c 'import os,sys; assert (os.stat(sys.argv[1]).st_mode & 0o777) == 0o700' "$LOCAL_ROOT"

  RUN_ID="$(python3 -c 'import secrets; print(secrets.token_hex(4))')"
  RUN_PANE_PREFIX="${INSTANCE_PREFIX}-${RUN_ID}-"
  LOCAL_INSTANCE="${INSTANCE_PREFIX}-local-${RUN_ID}"; REMOTE_INSTANCE="${INSTANCE_PREFIX}-mba-${RUN_ID}"
  LOCAL_CAND_PANE="${RUN_PANE_PREFIX}cand-l"; REMOTE_CAND_PANE="${RUN_PANE_PREFIX}cand-r"
  LOCAL_LINK_PANE="${RUN_PANE_PREFIX}link-l"; REMOTE_LINK_PANE="${RUN_PANE_PREFIX}link-r"
  LOCAL_SAMPLE_FILE="/private/tmp/${INSTANCE_PREFIX}-sample-${RUN_ID}.txt"
  printf 'a5d-bidir-ok-%s\n' "$RUN_ID" >"$LOCAL_SAMPLE_FILE"
  remote_read_file="$(discover_remote_read_file)"
  [[ -n "$remote_read_file" ]] || die "failed to discover readable remote file"
  emit log "remote_read_file_ready=true"

  pair_and_connect_host "$OWNER_HOST" "$LOCAL_INSTANCE" "$LOCAL_ROOT/config" "$ARTIFACT"
  pair_and_connect_host "$CANDIDATE_HOST" "$REMOTE_INSTANCE" "$REMOTE_ROOT/config" "$REMOTE_BIN"

  local port_py='import socket; s1=socket.socket(); s1.bind(("127.0.0.1",0)); s2=socket.socket(); s2.bind(("127.0.0.1",0)); print(s1.getsockname()[1], s2.getsockname()[1]); s1.close(); s2.close()'
  read -r local_rt_port local_tn_port <<<"$(run_on_host "$OWNER_HOST" --timeout 30 python3 -c "$port_py")"
  read -r remote_rt_port remote_tn_port <<<"$(run_on_host "$CANDIDATE_HOST" --timeout 30 python3 -c "$port_py")"
  [[ "$local_rt_port" != "$local_tn_port" && "$remote_rt_port" != "$remote_tn_port" ]] || die "allocated ports collided"

  configure_isolated_host "$OWNER_HOST" "$LOCAL_ROOT" "$local_rt_port" "$local_tn_port" "$owner_ip"
  configure_isolated_host "$CANDIDATE_HOST" "$REMOTE_ROOT" "$remote_rt_port" "$remote_tn_port" "$candidate_ip"

  start_pane "$OWNER_HOST" candidate "$LOCAL_CAND_PANE" "$ARTIFACT" "$LOCAL_ROOT" "$LOCAL_INSTANCE" "$local_rt_port"
  start_pane "$CANDIDATE_HOST" candidate "$REMOTE_CAND_PANE" "$REMOTE_BIN" "$REMOTE_ROOT" "$REMOTE_INSTANCE" "$remote_rt_port"
  emit log "local_candidate_initial=$(wait_health_listening "$OWNER_HOST" "$local_rt_port" "any" 45)"
  emit log "remote_candidate_initial=$(wait_health_listening "$CANDIDATE_HOST" "$remote_rt_port" "any" 45)"

  start_pane "$OWNER_HOST" link "$LOCAL_LINK_PANE" "$ARTIFACT" "$LOCAL_ROOT" "$LOCAL_INSTANCE" "$local_rt_port"
  start_pane "$CANDIDATE_HOST" link "$REMOTE_LINK_PANE" "$REMOTE_BIN" "$REMOTE_ROOT" "$REMOTE_INSTANCE" "$remote_rt_port"
  emit log "local_candidate_synced=$(wait_health_listening "$OWNER_HOST" "$local_rt_port" "true" 60)"
  emit log "remote_candidate_synced=$(wait_health_listening "$CANDIDATE_HOST" "$remote_rt_port" "true" 60)"

  MATRIX_RAN="true"
  e2e_py matrix "$ARTIFACT" "$LOCAL_ROOT" "$LOCAL_INSTANCE" "$REMOTE_DEV_ID" "$remote_read_file" "$MATRIX_JSON" \
    "$candidate_ip" "$CANDIDATE_HOST" "$REMOTE_BIN" "$REMOTE_ROOT" "$REMOTE_INSTANCE" "$LOCAL_DEV_ID" "$LOCAL_SAMPLE_FILE"
  run_restart_and_revocation_checks "$candidate_ip" "$remote_tn_port" "$remote_rt_port" "$remote_read_file"

  read -r bidir_ok restart_ok revoke_ok <<<"$(jq -r '[.smoke_candidate_to_owner.ok // false, .restart_503_recovery.passed // false, .revocation_within_5min.enforced // false] | @tsv' "$MATRIX_JSON")"
  if [[ "$bidir_ok" != "true" || "$restart_ok" != "true" || "$revoke_ok" != "true" ]]; then
    STOP_REASON="matrix_checks_incomplete(bidir_ok=$bidir_ok,restart_ok=$restart_ok,revoke_ok=$revoke_ok)"; return 1
  fi
  STOP_REASON="completed"
}

main "$@"
