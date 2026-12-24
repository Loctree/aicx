#!/usr/bin/env bash
set -euo pipefail
# Repair an existing macOS MCP LaunchAgent without resetting its bind address,
# port, allowed-host list, logging, or other operator-owned configuration.
# Two things are always removed: the retired --no-require-auth flag (Bearer auth
# is always enforced) and secret-named EnvironmentVariables keys (*_API_KEY,
# *_TOKEN, *_SECRET, *_PASSWORD). Values are written to <AICX_HOME>/secrets.env
# before those keys are deleted. Only key NAMES are printed, never values.
# PATH, RUST_LOG, AICX_HOME and any other non-secret variable are preserved.

LABEL="com.loctree.aicx.mcp"
LEGACY_LABEL="io.vetcoders.aicx.mcp"
CANONICAL_PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
LEGACY_PLIST="$HOME/Library/LaunchAgents/$LEGACY_LABEL.plist"

note() { printf '  %s\n' "$*"; }

# Follow symlinks without python or `readlink -f` (portable to old macOS).
resolve_symlinks() {
  local target="$1" link hops=0
  while [ -L "$target" ] && [ "$hops" -lt 40 ]; do
    link="$(readlink "$target")" || break
    case "$link" in
      /*) target="$link" ;;
      *) target="$(dirname "$target")/$link" ;;
    esac
    hops=$((hops + 1))
  done
  printf '%s' "$target"
}

# Canonical npm prefix owner before the first `/node_modules/@loctree/` segment
# so nested and hoisted layouts under the same npm prefix share one identity.
npm_prefix_owner_for_binary() {
  local target="$1" prefix
  case "$target" in
    */node_modules/@loctree/*)
      prefix="${target%%/node_modules/@loctree/*}"
      if [ -d "$prefix" ]; then
        (cd "$prefix" 2>/dev/null && pwd -P) || printf '%s' "$prefix"
      else
        printf '%s' "$prefix"
      fi
      ;;
  esac
}

# Atomically point a stable user-owned symlink outside node_modules at the
# resolved native Mach-O binary so the LaunchAgent entry survives npm upgrades.
link_managed_npm_native_bin() {
  local target="$1" link_dir="$HOME/.aicx/bin" link_path tmp_link existing_target owner_prefix tmp_owner
  link_path="$link_dir/aicx"
  if [ -L "$link_path" ]; then
    existing_target="$(readlink "$link_path" 2>/dev/null || true)"
    case "$existing_target" in
      */node_modules/@loctree/aicx-*/bin/aicx) ;;
      *)
        echo "Error: refusing to overwrite foreign symlink at $link_path -> $existing_target" >&2
        echo "Move or remove $link_path manually, or pass a standalone AICX_BIN, then rerun." >&2
        return 1
        ;;
    esac
  elif [ -e "$link_path" ]; then
    echo "Error: refusing to overwrite existing non-symlink file at $link_path" >&2
    echo "Move or remove $link_path manually, or pass a standalone AICX_BIN, then rerun." >&2
    return 1
  fi
  mkdir -p "$link_dir"
  tmp_link="$link_dir/.aicx.link.$$"
  rm -f "$tmp_link"
  ln -s "$target" "$tmp_link"
  mv -f "$tmp_link" "$link_path"
  owner_prefix="$(npm_prefix_owner_for_binary "$target")"
  if [ -n "$owner_prefix" ]; then
    tmp_owner="$link_dir/.aicx.owner.$$"
    printf '%s\n' "$owner_prefix" > "$tmp_owner"
    mv -f "$tmp_owner" "$link_dir/aicx.owner"
  fi
  printf '%s' "$link_path"
}

resolve_native_aicx_bin() {
  local bin="$1" real first pkg_dir arch candidate
  if [ "$(uname -s)" != "Darwin" ]; then
    printf '%s' "$bin"
    return 0
  fi
  real="$(resolve_symlinks "$bin")"
  case "$real" in
    */node_modules/@loctree/aicx-*/bin/aicx)
      if [ -x "$real" ] && [ -f "$real" ]; then
        link_managed_npm_native_bin "$real" || return $?
        return 0
      fi
      ;;
  esac
  first="$(head -n 1 "$real" 2>/dev/null | tr -d '\000' | head -c 64 || true)"
  case "$first" in
    '#!/usr/bin/env node'*) ;;
    *)
      printf '%s' "$bin"
      return 0
      ;;
  esac
  case "$(uname -m)" in
    arm64) arch="darwin-arm64" ;;
    x86_64) arch="darwin-x64" ;;
    *)
      printf '%s' "$bin"
      return 0
      ;;
  esac
  pkg_dir="$(cd "$(dirname "$real")/.." 2>/dev/null && pwd || true)"
  if [ -n "$pkg_dir" ]; then
    for candidate in \
      "$pkg_dir/node_modules/@loctree/aicx-$arch/bin/aicx" \
      "$(dirname "$pkg_dir")/aicx-$arch/bin/aicx"; do
      if [ -x "$candidate" ] && [ -f "$candidate" ]; then
        link_managed_npm_native_bin "$candidate" || return $?
        return 0
      fi
    done
  fi
  printf '%s' "$bin"
}

# Secret-named keys are migrated by tools/plist_secret_migrate.py before removal.
# AICX_PLIST_SECRET_HELPER is the embedded path used by `bash -s` (no $0 sibling).
plist_secret_helper() {
  if [ -n "${AICX_PLIST_SECRET_HELPER:-}" ] && [ -f "$AICX_PLIST_SECRET_HELPER" ]; then
    printf '%s\n' "$AICX_PLIST_SECRET_HELPER"
    return 0
  fi
  local source_path="${BASH_SOURCE[0]:-}"
  if [ -n "$source_path" ] && [ -f "$source_path" ]; then
    local beside
    beside="$(cd "$(dirname "$source_path")" && pwd)/plist_secret_migrate.py"
    if [ -f "$beside" ]; then
      printf '%s\n' "$beside"
      return 0
    fi
  fi
  return 1
}

# Return 0 when migration must run. Return 1 only when the helper's scan
# parsed the plist and found no secret-named key. scan uses the same
# SECRET_NAME predicate as migrate. A missing helper, a checker crash, or an
# unreadable plist also returns 0: treating that as "clean" would skip
# migration and drop the key.
plist_needs_secret_migration() {
  local file="$1"
  local helper status=0
  if [ ! -f "$file" ]; then
    return 1
  fi
  if ! helper="$(plist_secret_helper)"; then
    return 0
  fi
  python3 -I "$helper" scan "$file" || status=$?
  if [ "$status" -eq 0 ]; then
    return 1
  fi
  return 0
}

migrate_plist_secrets() {
  local plist="$1"
  local mode="${2:-report}"
  local helper
  if [ ! -f "$plist" ]; then
    return 0
  fi
  if ! plist_needs_secret_migration "$plist"; then
    return 0
  fi
  if ! helper="$(plist_secret_helper)"; then
    printf '  kept secret env keys in plist: migration helper is missing\n'
    return 3
  fi
  # Status 3 keeps a key on purpose. Any other failure is a helper crash:
  # leave the keys in the plist and let repair continue.
  local status=0
  python3 -I "$helper" migrate "$plist" "$mode" plist || status=$?
  if [ "$status" -eq 0 ] || [ "$status" -eq 3 ]; then
    return "$status"
  fi
  printf '  kept secret env keys in plist: migration helper failed\n'
  return 3
}

# Move secret values into secrets.env, then drop those keys. Exit 3 (a key kept
# on purpose) does not abort repair: the key is still in the plist.
strip_secret_env() {
  local status=0
  migrate_plist_secrets "$@" || status=$?
  if [ "$status" -eq 3 ]; then
    return 0
  fi
  return "$status"
}
gui_domain() { printf 'gui/%s' "$(id -u)"; }

# launchd removes a booted-out job asynchronously; an immediate bootstrap of
# the same label races that removal and fails with "Bootstrap failed: 5:
# Input/output error". Wait for the label to disappear, and retry bootstrap.
BOOTSTRAP_ATTEMPTS="${AICX_RUNTIME_BOOTSTRAP_ATTEMPTS:-5}"

# launchd's own listing is the only truth for "loaded"; bootstrap's exit
# status is not (it reports EIO for races and for already-loaded labels).
service_loaded() {
  launchctl print "$(gui_domain)/$1" >/dev/null 2>&1
}

# "Bootstrap failed: 5: Input/output error" carries no cause. Attach what
# launchd knows: the job's state and last exit code while it is listed, and
# whether the label is disabled in the GUI domain.
launchd_diagnostics() {
  local label="$1"
  local target
  local state
  local disabled
  target="$(gui_domain)/$label"
  state="$(launchctl print "$target" 2>&1 | grep -E 'state =|last exit code =' | sed 's/^[[:space:]]*//' || true)"
  disabled="$(launchctl print-disabled "$(gui_domain)" 2>/dev/null | grep -F "\"$label\"" | sed 's/^[[:space:]]*//' || true)"
  printf 'launchd diagnostics for %s:\n' "$target" >&2
  if [ -n "$state" ]; then
    printf '%s\n' "$state" | sed 's/^/  /' >&2
  else
    printf '  launchctl print: service is not loaded\n' >&2
  fi
  if [ -n "$disabled" ]; then
    printf '  launchctl print-disabled: %s\n' "$disabled" >&2
  fi
}

wait_until_unloaded() {
  local label="$1"
  local tries=20
  while service_loaded "$label"; do
    tries=$((tries - 1))
    if [ "$tries" -le 0 ]; then
      return 1
    fi
    sleep 0.25
  done
  return 0
}

bootout_and_wait() {
  local label="$1"
  launchctl bootout "$(gui_domain)/$label" 2>/dev/null || true
  wait_until_unloaded "$label" || true
}

bootstrap_with_retry() {
  local plist="$1"
  local label="$2"
  local attempt=1
  local err=""
  while :; do
    err="$(launchctl bootstrap "$(gui_domain)" "$plist" 2>&1)" || true
    if service_loaded "$label"; then
      return 0
    fi
    if [ "$attempt" -ge "$BOOTSTRAP_ATTEMPTS" ]; then
      break
    fi
    attempt=$((attempt + 1))
    sleep 0.5
  done
  if [ -n "$err" ]; then
    printf '%s\n' "$err" >&2
  fi
  printf 'launchctl bootstrap %s %s: job not listed after %s attempt(s)\n' \
    "$(gui_domain)" "$plist" "$attempt" >&2
  launchd_diagnostics "$label"
  return 1
}

if [ "$(uname -s)" != "Darwin" ]; then
  note "runtime repair: skipped (launchd-only; this host is $(uname -s))"
  exit 0
fi

MANAGER="$(launchctl managername 2>/dev/null || true)"
if [ "$MANAGER" != "Aqua" ]; then
  echo "Error: runtime repair must run from a macOS GUI login (launchctl managername=${MANAGER:-unknown}); no service changes made" >&2
  exit 1
fi

SOURCE_PLIST="$CANONICAL_PLIST"
if [ ! -f "$SOURCE_PLIST" ]; then
  SOURCE_PLIST="$LEGACY_PLIST"
fi
if [ ! -f "$SOURCE_PLIST" ]; then
  echo "Error: no AICX MCP LaunchAgent found; install the service before repairing it" >&2
  exit 1
fi
# Preserve a working operator-selected launcher unless explicitly overridden.
# Standalone aicx-mcp registrations migrate to the hybrid sibling, never
# receive the unsupported `serve` subcommand themselves.
if [ -z "${AICX_BIN:-}" ]; then
  AICX_BIN="$(plutil -extract ProgramArguments json -o - "$SOURCE_PLIST" | python3 -c '
import json, sys
args = json.load(sys.stdin)
print(args[0] if isinstance(args, list) and args and isinstance(args[0], str) else "")
')"
  if [ "$(basename "$AICX_BIN")" = "aicx-mcp" ]; then
    AICX_BIN="$(dirname "$AICX_BIN")/aicx"
  fi
  case "$AICX_BIN" in
    */node_modules/@loctree/aicx-*/bin/aicx)
      PATH_AICX="$(command -v aicx || true)"
      if [ -n "$PATH_AICX" ] && [ -x "$PATH_AICX" ]; then
        AICX_BIN="$PATH_AICX"
      fi
      ;;
  esac
  if [ ! -x "$AICX_BIN" ]; then
    AICX_BIN="$(command -v aicx || true)"
  fi
elif [ "$(basename "$AICX_BIN")" = "aicx-mcp" ]; then
  AICX_BIN="$(dirname "$AICX_BIN")/aicx"
fi
if [ -z "$AICX_BIN" ] || [ ! -x "$AICX_BIN" ]; then
  echo "Error: runtime repair could not resolve an executable hybrid aicx launcher" >&2
  exit 1
fi
AICX_BIN="$(resolve_native_aicx_bin "$AICX_BIN")"
CANONICAL_WAS_LOADED=0
LEGACY_WAS_LOADED=0
if service_loaded "$LABEL"; then
  CANONICAL_WAS_LOADED=1
fi
if service_loaded "$LEGACY_LABEL"; then
  LEGACY_WAS_LOADED=1
fi

mkdir -p "$HOME/Library/LaunchAgents"
# Persist secret values before the rollback snapshot. Rollback copies that
# snapshot, so it must not still hold the plaintext.
if ! strip_secret_env "$SOURCE_PLIST"; then
  exit 1
fi
if [ "$SOURCE_PLIST" != "$LEGACY_PLIST" ] && [ -f "$LEGACY_PLIST" ]; then
  strip_secret_env "$LEGACY_PLIST" || true
fi
BACKUP_PLIST="$(mktemp "${TMPDIR:-/tmp}/aicx-mcp-plist.XXXXXX")"
cp "$SOURCE_PLIST" "$BACKUP_PLIST"
CANONICAL_EXISTED=1
if [ "$SOURCE_PLIST" = "$LEGACY_PLIST" ]; then
  CANONICAL_EXISTED=0
  cp "$LEGACY_PLIST" "$CANONICAL_PLIST"
fi
SERVICE_STOPPED=0
LEGACY_ARCHIVE=""
restore_plist() {
  if [ "$CANONICAL_EXISTED" = "1" ]; then
    cp "$BACKUP_PLIST" "$CANONICAL_PLIST"
  else
    rm -f "$CANONICAL_PLIST"
  fi
}
rollback_on_exit() {
  status=$?
  trap - EXIT
  if [ "$status" -ne 0 ]; then
    restore_plist
    if [ "$SERVICE_STOPPED" = "1" ]; then
      bootout_and_wait "$LABEL"
      bootout_and_wait "$LEGACY_LABEL"
      if [ -n "$LEGACY_ARCHIVE" ] && [ -f "$LEGACY_ARCHIVE" ]; then
        if [ -f "$LEGACY_PLIST" ]; then
          rm -f "$LEGACY_ARCHIVE"
        else
          mv -f "$LEGACY_ARCHIVE" "$LEGACY_PLIST"
        fi
      fi
      if [ "$CANONICAL_WAS_LOADED" = "1" ]; then
        bootstrap_with_retry "$CANONICAL_PLIST" "$LABEL" || true
      fi
      if [ "$LEGACY_WAS_LOADED" = "1" ]; then
        bootstrap_with_retry "$LEGACY_PLIST" "$LEGACY_LABEL" || true
      fi
      # Loaded state counts as restored only when launchd lists every job
      # that was loaded before repair began, checked after all reloads ran.
      # A restored file with a dead service is an outage, not a warning.
      reload_failed=0
      if [ "$CANONICAL_WAS_LOADED" = "1" ] && ! service_loaded "$LABEL"; then
        reload_failed=1
        echo "Error: previous MCP plist restored at $CANONICAL_PLIST, but launchd could not reload the service — MCP is DOWN until you run: launchctl bootstrap $(gui_domain) $CANONICAL_PLIST" >&2
      fi
      if [ "$LEGACY_WAS_LOADED" = "1" ] && ! service_loaded "$LEGACY_LABEL"; then
        reload_failed=1
        echo "Error: previous MCP plist restored at $LEGACY_PLIST, but launchd could not reload the service — MCP is DOWN until you run: launchctl bootstrap $(gui_domain) $LEGACY_PLIST" >&2
      fi
      if [ "$CANONICAL_WAS_LOADED" = "0" ] && [ "$LEGACY_WAS_LOADED" = "0" ]; then
        note "rollback: previous MCP plist restored; previous services remained unloaded"
      elif [ "$reload_failed" = "0" ]; then
        note "rollback: previous MCP plist and loaded state restored (verified via launchctl print)"
      fi
    fi
  fi
  rm -f "$BACKUP_PLIST"
  exit "$status"
}
trap rollback_on_exit EXIT

# Preserve every operator-owned argument, while normalizing the executable,
# native subcommand, the one flag that keeps the long-lived server a reader, and
# dropping the retired --no-require-auth opt-out.
/usr/libexec/PlistBuddy -c "Set :Label $LABEL" "$CANONICAL_PLIST"
NORMALIZED_ARGS="$({
  plutil -extract ProgramArguments json -o - "$CANONICAL_PLIST"
} | python3 -c '
import json
import sys

args = json.load(sys.stdin)
if not isinstance(args, list) or not args or not all(isinstance(arg, str) for arg in args):
    raise SystemExit("ProgramArguments must be a non-empty string array")

tail = args[1:]
if tail and tail[0] == "serve":
    tail = tail[1:]
tail = [
    arg for arg in tail
    if arg not in {
        "--experimental-auto-refresh",
        "--no-auto-refresh",
        "--no-require-auth",
    }
]
print(json.dumps([sys.argv[1], "serve", *tail, "--no-auto-refresh"]))
' "$AICX_BIN")"
plutil -replace ProgramArguments -json "$NORMALIZED_ARGS" "$CANONICAL_PLIST"
strip_secret_env "$CANONICAL_PLIST"
if [ "$SOURCE_PLIST" != "$LEGACY_PLIST" ] && [ -f "$LEGACY_PLIST" ]; then
  strip_secret_env "$LEGACY_PLIST" || true
fi
plutil -lint "$CANONICAL_PLIST" >/dev/null

HEALTH_URL="$(plutil -extract ProgramArguments json -o - "$CANONICAL_PLIST" | python3 -c '
import json
import sys

args = json.load(sys.stdin)
def option(name, default):
    try:
        return args[args.index(name) + 1]
    except (ValueError, IndexError):
        return default

host = option("--host", "127.0.0.1")
port = option("--port", "8044")
if host in {"0.0.0.0", "::"}:
    host = "127.0.0.1"
if ":" in host and not host.startswith("["):
    host = f"[{host}]"
print(f"http://{host}:{port}/health")
')"
MCP_PORT="$(plutil -extract ProgramArguments json -o - "$CANONICAL_PLIST" | python3 -c '
import json
import sys

args = json.load(sys.stdin)
try:
    print(args[args.index("--port") + 1])
except (ValueError, IndexError):
    print("8044")
')"
MCP_HOST="$(plutil -extract ProgramArguments json -o - "$CANONICAL_PLIST" | python3 -c '
import json
import sys

args = json.load(sys.stdin)
try:
    print(args[args.index("--host") + 1])
except (ValueError, IndexError):
    print("127.0.0.1")
')"
HEALTH_ATTEMPTS="${AICX_RUNTIME_HEALTH_ATTEMPTS:-10}"
case "$HEALTH_ATTEMPTS" in
  ''|*[!0-9]*|0)
    echo "Error: AICX_RUNTIME_HEALTH_ATTEMPTS must be a positive integer" >&2
    exit 1
    ;;
esac
case "$BOOTSTRAP_ATTEMPTS" in
  ''|*[!0-9]*|0)
    echo "Error: AICX_RUNTIME_BOOTSTRAP_ATTEMPTS must be a positive integer" >&2
    exit 1
    ;;
esac

launchd_job_pid() {
  launchctl print "$(gui_domain)/$LABEL" 2>/dev/null | awk '
    $1 == "pid" && $2 == "=" && $3 ~ /^[0-9]+$/ { print $3; exit }
  '
}

pid_descends_from() {
  local candidate="$1"
  local ancestor="$2"
  local depth=0
  local parent

  while [ "$depth" -lt 8 ]; do
    if [ "$candidate" = "$ancestor" ]; then
      return 0
    fi
    parent="$(ps -o ppid= -p "$candidate" 2>/dev/null | tr -d '[:space:]')"
    case "$parent" in
      ''|*[!0-9]*) return 1 ;;
    esac
    if [ "$parent" -le 1 ] || [ "$parent" = "$candidate" ]; then
      return 1
    fi
    candidate="$parent"
    depth=$((depth + 1))
  done
  return 1
}

socket_owned_by_launchd_job() {
  local job_pid
  local lsof_host
  local lsof_selector
  local listener_pid
  local listener_pids

  job_pid="$(launchd_job_pid)"
  case "$job_pid" in
    ''|*[!0-9]*) return 1 ;;
  esac
  lsof_host="$MCP_HOST"
  case "$lsof_host" in
    0.0.0.0|::) lsof_selector="-iTCP:${MCP_PORT}" ;;
    *:*) lsof_selector="-iTCP@[${lsof_host}]:${MCP_PORT}" ;;
    *) lsof_selector="-iTCP@${lsof_host}:${MCP_PORT}" ;;
  esac
  listener_pids="$(lsof -nP -a "$lsof_selector" -sTCP:LISTEN -Fp 2>/dev/null | sed -n 's/^p\([0-9][0-9]*\)$/\1/p')"
  for listener_pid in $listener_pids; do
    if pid_descends_from "$listener_pid" "$job_pid"; then
      return 0
    fi
  done
  return 1
}

SERVICE_STOPPED=1
bootout_and_wait "$LEGACY_LABEL"
bootout_and_wait "$LABEL"
if ! bootstrap_with_retry "$CANONICAL_PLIST" "$LABEL"; then
  echo "Error: repaired MCP service did not load; rolling back" >&2
  exit 1
fi

ready=0
attempt=1
while [ "$attempt" -le "$HEALTH_ATTEMPTS" ]; do
  HTTP_STATUS="$(curl --silent --show-error --noproxy '*' \
      --connect-timeout 1 --max-time 2 --output /dev/null \
      --write-out '%{http_code}' "$HEALTH_URL" || true)"
  if [ "$HTTP_STATUS" = "200" ] && socket_owned_by_launchd_job; then
    ready=1
    break
  fi
  if [ "$attempt" -lt "$HEALTH_ATTEMPTS" ]; then
    sleep 0.25
  fi
  attempt=$((attempt + 1))
done
if [ "$ready" != "1" ]; then
  # The repaired job is still listed here, so launchd can say how it died.
  launchd_diagnostics "$LABEL"
  echo "Error: repaired MCP service did not own the listening socket and return HTTP 200 at $HEALTH_URL; rolling back" >&2
  exit 1
fi

if [ -f "$LEGACY_PLIST" ]; then
  LEGACY_ARCHIVE="$(mktemp "${LEGACY_PLIST}.migrated.$(date -u +%Y%m%dT%H%M%SZ).XXXXXX")"
  mv -f "$LEGACY_PLIST" "$LEGACY_ARCHIVE"
fi

trap - EXIT
rm -f "$BACKUP_PLIST"

note "mcp runtime: $LABEL is ready at $HEALTH_URL via $AICX_BIN serve"
note "mcp refresh: disabled in the long-lived reader (--no-auto-refresh)"
if [ -n "$LEGACY_ARCHIVE" ]; then
  note "legacy MCP plist archived: $LEGACY_ARCHIVE"
fi
