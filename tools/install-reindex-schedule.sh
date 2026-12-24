#!/usr/bin/env bash
set -euo pipefail
# install-reindex-schedule.sh — background reindex cadence for AICX (macOS).
#
# Installs a per-user LaunchAgent that runs the native
#   aicx maintain --scheduled
# every AICX_REINDEX_INTERVAL seconds (default 8640 = 2 h 24 min), so the catalog
# admits new sessions and the lexical index republishes without anyone
# remembering to run it. launchd serializes per-label, so a long rebuild
# never overlaps the next tick. ProgramArguments is exactly
# [<aicx>, "maintain", "--scheduled"]: no /bin/sh -c, no interpreter script, and
# no secret in EnvironmentVariables (API keys come from <AICX_HOME>/secrets.env,
# which aicx loads itself). A macOS TCC denial exits 78 with one clear line.
#
# Usage:
#   bash tools/install-reindex-schedule.sh              # install / refresh
#   bash tools/install-reindex-schedule.sh --uninstall  # remove agent + plist
#
# Env:
#   AICX_REINDEX_INTERVAL  seconds between runs (default 8640)
#   AICX_BIN               explicit aicx binary (default: resolve from PATH)
#
# Non-macOS hosts: prints a note and exits 0 (the schedule is launchd-only
# for now; a systemd user timer is the natural Linux counterpart).

LABEL="com.loctree.aicx.reindex"
LEGACY_LABEL="io.vetcoders.aicx.reindex"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
LEGACY_PLIST="$HOME/Library/LaunchAgents/$LEGACY_LABEL.plist"
LOG_DIR="$HOME/.aicx/logs"
INTERVAL="${AICX_REINDEX_INTERVAL:-8640}"

note() { printf '  %s\n' "$*"; }

xml_escape() {
  printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' -e 's/"/\&quot;/g' -e "s/'/\&apos;/g"
}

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
# resolved native Mach-O binary so the LaunchAgent entry survives npm upgrades
# even when npm changes nested/hoisted or store directory layouts.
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

# macOS TCC (Full Disk Access, Removable Volumes) attributes a launchd job to the
# executable it runs. The npm install puts a `#!/usr/bin/env node` shim on PATH,
# so a plist pointing at it would make the grant target `node`, not `aicx`. When
# AICX_BIN is that shim (or already points inside npm's node_modules layout) and
# the platform package's native Mach-O exists, point a stable symlink at the
# Mach-O and return the symlink. Anything else (a real non-npm binary, a custom
# stub, a missing sibling) is returned untouched.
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
  # <...>/node_modules/@loctree/aicx/bin/aicx -> <...>/node_modules/@loctree/aicx
  pkg_dir="$(cd "$(dirname "$real")/.." 2>/dev/null && pwd || true)"
  if [ -n "$pkg_dir" ]; then
    # Nested (global installs) first, then hoisted next to the wrapper package.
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

# A previous plist is only worth restoring on rollback when it is not an
# interpreter/script loop. Secret-named keys are migrated before that check.
# Key NAMES are reported, never values.
plist_is_restorable() {
  local file="$1"
  if grep -Eiq 'python|\.py</string>' "$file" 2>/dev/null; then
    return 1
  fi
  return 0
}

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

# Return 0 when migration must run. Return 1 only when the plist was parsed
# and its EnvironmentVariables dict has no secret-named key. A missing dict
# is clean and does not need python3. macOS plutil writes that missing-key
# error to stdout when -o - is set, not to stderr. When the dict exists,
# classification is `scan` on the migration helper: the same SECRET_NAME
# predicate migrate uses, applied to decoded keys. A missing helper or a
# failed scan returns 0 so the plist is not overwritten.
plist_needs_secret_migration() {
  local file="$1"
  local status=0 err helper
  if [ ! -f "$file" ]; then
    return 1
  fi
  err="$(mktemp "${TMPDIR:-/tmp}/aicx-plist-check.XXXXXX")"
  plutil -extract EnvironmentVariables json -o - "$file" >"$err" 2>&1 || status=$?
  if [ "$status" -ne 0 ]; then
    if grep -q "No value at that key path" "$err"; then
      rm -f "$err"
      return 1
    fi
    rm -f "$err"
    return 0
  fi
  rm -f "$err"
  if ! helper="$(plist_secret_helper)"; then
    return 0
  fi
  status=0
  python3 -I "$helper" scan "$file" || status=$?
  if [ "$status" -eq 0 ]; then
    return 1
  fi
  return 0
}

# Exit 3 means at least one secret key was kept. Callers must not overwrite
# the plist after that, or the kept value would be deleted anyway.
migrate_plist_secrets() {
  local plist="$1"
  local mode="${2:-report}"
  local home_policy="${3:-plist}"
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
  # Status 3 keeps a key on purpose. Any other failure is a helper crash.
  # Return 3 so the caller does not replace the plist and drop the key.
  local status=0
  python3 -I "$helper" migrate "$plist" "$mode" "$home_policy" || status=$?
  if [ "$status" -eq 0 ] || [ "$status" -eq 3 ]; then
    return "$status"
  fi
  printf '  kept secret env keys in plist: migration helper failed\n'
  return 3
}

if [ "$(uname -s)" != "Darwin" ]; then
  note "reindex schedule: skipped (launchd-only; this host is $(uname -s))"
  exit 0
fi

gui_domain() { printf 'gui/%s' "$(id -u)"; }

# launchd removes a booted-out job asynchronously; an immediate bootstrap of
# the same label races that removal and fails with "Bootstrap failed: 5:
# Input/output error". Wait for the label to disappear, and retry bootstrap.
BOOTSTRAP_ATTEMPTS="${AICX_RUNTIME_BOOTSTRAP_ATTEMPTS:-5}"
case "$BOOTSTRAP_ATTEMPTS" in
  ''|*[!0-9]*|0)
    echo "Error: AICX_RUNTIME_BOOTSTRAP_ATTEMPTS must be a positive integer" >&2
    exit 1
    ;;
esac

wait_until_unloaded() {
  local label="$1"
  local tries=20
  while launchctl print "$(gui_domain)/$label" >/dev/null 2>&1; do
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
    if launchctl print "$(gui_domain)/$label" >/dev/null 2>&1; then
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
  return 1
}

if [ "${1:-}" = "--uninstall" ]; then
  launchctl bootout "$(gui_domain)/$LABEL" 2>/dev/null || true
  rm -f "$PLIST"
  launchctl bootout "$(gui_domain)/$LEGACY_LABEL" 2>/dev/null || true
  rm -f "$LEGACY_PLIST"
  note "reindex schedule: removed ($LABEL)"
  exit 0
fi

# Resolve the aicx binary the agent should run. An absolute PATH export in
# the job covers helpers aicx may spawn; the resolved binary pins identity.
AICX_BIN="${AICX_BIN:-$(command -v aicx || true)}"
if [ -z "$AICX_BIN" ]; then
  note "reindex schedule: skipped (aicx not on PATH yet — rerun after install)"
  exit 0
fi
AICX_DIR="$(dirname "$AICX_BIN")"
# The plist runs the native Mach-O, never the npm `node` shim (TCC grants follow
# the executable launchd starts).
AICX_BIN="$(resolve_native_aicx_bin "$AICX_BIN")"

case "$INTERVAL" in
  ''|*[!0-9]*)
    echo "Error: AICX_REINDEX_INTERVAL must be a positive integer (got '$INTERVAL')" >&2
    exit 1
    ;;
esac

mkdir -p "$HOME/Library/LaunchAgents" "$LOG_DIR"

CANONICAL_BACKUP="$(mktemp "${TMPDIR:-/tmp}/aicx-reindex-canonical.XXXXXX")"
LEGACY_BACKUP="$(mktemp "${TMPDIR:-/tmp}/aicx-reindex-legacy.XXXXXX")"
CANONICAL_ORIGINAL=""
LEGACY_ORIGINAL=""
CANONICAL_EXISTED=0
LEGACY_EXISTED=0
# Snapshot both units before either migration commits. A legacy refusal used
# to exit after the canonical plist had already been retargeted, and the
# rollback trap was not installed yet.
if [ -f "$PLIST" ]; then
  CANONICAL_ORIGINAL="$(mktemp "${TMPDIR:-/tmp}/aicx-reindex-canonical-orig.XXXXXX")"
  cp "$PLIST" "$CANONICAL_ORIGINAL"
fi
if [ -f "$LEGACY_PLIST" ]; then
  LEGACY_ORIGINAL="$(mktemp "${TMPDIR:-/tmp}/aicx-reindex-legacy-orig.XXXXXX")"
  cp "$LEGACY_PLIST" "$LEGACY_ORIGINAL"
fi
migration_failed=0
if [ -f "$PLIST" ]; then
  if ! migrate_plist_secrets "$PLIST" report replacement; then
    migration_failed=1
  fi
fi
if [ -f "$LEGACY_PLIST" ]; then
  if ! migrate_plist_secrets "$LEGACY_PLIST" report replacement; then
    migration_failed=1
  fi
fi
if [ "$migration_failed" -ne 0 ]; then
  if [ -n "$CANONICAL_ORIGINAL" ]; then
    cp "$CANONICAL_ORIGINAL" "$PLIST"
  fi
  if [ -n "$LEGACY_ORIGINAL" ]; then
    cp "$LEGACY_ORIGINAL" "$LEGACY_PLIST"
  fi
  rm -f "$CANONICAL_BACKUP" "$LEGACY_BACKUP" "$CANONICAL_ORIGINAL" "$LEGACY_ORIGINAL"
  echo "Error: reindex schedule kept secret env keys; the plist was not replaced" >&2
  exit 1
fi
rm -f "$CANONICAL_ORIGINAL" "$LEGACY_ORIGINAL"
if [ -f "$PLIST" ]; then
  if plist_is_restorable "$PLIST"; then
    CANONICAL_EXISTED=1
    cp "$PLIST" "$CANONICAL_BACKUP"
  else
    note "reindex schedule: existing $LABEL plist is an interpreter loop; rollback will not restore it"
  fi
fi
if [ -f "$LEGACY_PLIST" ]; then
  if plist_is_restorable "$LEGACY_PLIST"; then
    LEGACY_EXISTED=1
    cp "$LEGACY_PLIST" "$LEGACY_BACKUP"
  else
    note "reindex schedule: existing $LEGACY_LABEL plist is an interpreter loop; rollback will not restore it"
  fi
fi
CANONICAL_WAS_LOADED=0
LEGACY_WAS_LOADED=0
SERVICES_TOUCHED=0
TRANSACTION_ACTIVE=1
LEGACY_ARCHIVE=""

restore_file() {
  local existed="$1"
  local backup="$2"
  local target="$3"
  if [ "$existed" = "1" ]; then
    cp "$backup" "$target"
  else
    rm -f "$target"
  fi
}

cleanup_backups() {
  rm -f "$CANONICAL_BACKUP" "$LEGACY_BACKUP"
}

rollback_on_exit() {
  status=$?
  trap - EXIT
  if [ "$status" -ne 0 ] && [ "$TRANSACTION_ACTIVE" = "1" ]; then
    if [ "$SERVICES_TOUCHED" = "1" ]; then
      bootout_and_wait "$LABEL"
      bootout_and_wait "$LEGACY_LABEL"
    fi
    restore_file "$CANONICAL_EXISTED" "$CANONICAL_BACKUP" "$PLIST"
    restore_file "$LEGACY_EXISTED" "$LEGACY_BACKUP" "$LEGACY_PLIST"
    if [ -n "$LEGACY_ARCHIVE" ]; then
      rm -f "$LEGACY_ARCHIVE"
    fi
    reload_failed=0
    # A plist that was not restorable (secret-bearing / interpreter loop) is never reloaded.
    if [ "$SERVICES_TOUCHED" = "1" ] && [ "$CANONICAL_WAS_LOADED" = "1" ] && [ "$CANONICAL_EXISTED" = "1" ]; then
      if ! bootstrap_with_retry "$PLIST" "$LABEL"; then
        reload_failed=1
        echo "Recover manually: launchctl bootstrap $(gui_domain) $PLIST" >&2
      fi
    fi
    if [ "$SERVICES_TOUCHED" = "1" ] && [ "$LEGACY_WAS_LOADED" = "1" ] && [ "$LEGACY_EXISTED" = "1" ]; then
      if ! bootstrap_with_retry "$LEGACY_PLIST" "$LEGACY_LABEL"; then
        reload_failed=1
        echo "Recover manually: launchctl bootstrap $(gui_domain) $LEGACY_PLIST" >&2
      fi
    fi
    if [ "$reload_failed" = "0" ]; then
      note "reindex rollback: previous plist files and loaded state restored"
    else
      echo "Warning: previous reindex plist files restored, but a prior loaded job could not be reloaded" >&2
    fi
  fi
  cleanup_backups
  exit "$status"
}
trap rollback_on_exit EXIT

AICX_BIN_XML="$(xml_escape "$AICX_BIN")"
PATH_XML="$(xml_escape "$AICX_DIR:/usr/bin:/bin:$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin")"
LOG_DIR_XML="$(xml_escape "$LOG_DIR")"
# Non-secret pointer so the job uses the same AICX home (and secrets.env) as the installer.
AICX_HOME_ENV_XML=""
if [ -n "${AICX_HOME:-}" ]; then
  AICX_HOME_ENV_XML="
    <key>AICX_HOME</key>
    <string>$(xml_escape "$AICX_HOME")</string>"
fi

cat > "$PLIST" <<PLIST_EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>$LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>$AICX_BIN_XML</string>
    <string>maintain</string>
    <string>--scheduled</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>$PATH_XML</string>$AICX_HOME_ENV_XML
  </dict>
  <key>StartInterval</key>
  <integer>$INTERVAL</integer>
  <key>RunAtLoad</key>
  <false/>
  <key>ProcessType</key>
  <string>Background</string>
  <key>LowPriorityBackgroundIO</key>
  <true/>
  <key>Nice</key>
  <integer>10</integer>
  <key>StandardOutPath</key>
  <string>$LOG_DIR_XML/aicx-reindex.out.log</string>
  <key>StandardErrorPath</key>
  <string>$LOG_DIR_XML/aicx-reindex.err.log</string>
</dict>
</plist>
PLIST_EOF

plutil -lint "$PLIST" >/dev/null

MANAGER="$(launchctl managername 2>/dev/null || true)"
if [ "$MANAGER" != "Aqua" ]; then
  TRANSACTION_ACTIVE=0
  trap - EXIT
  cleanup_backups
  note "reindex schedule: plist written to $PLIST"
  note "reindex schedule: not loaded — this shell is not an Aqua login (launchctl managername=${MANAGER:-unknown})"
  note "reindex schedule: it loads at the next GUI login; do not run this as root"
  exit 0
fi

# Capture the exact launchd state before changing either registration. A failed
# bootstrap restores both plist files and reloads only jobs that were loaded.
if launchctl print "$(gui_domain)/$LABEL" >/dev/null 2>&1; then
  CANONICAL_WAS_LOADED=1
fi
if launchctl print "$(gui_domain)/$LEGACY_LABEL" >/dev/null 2>&1; then
  LEGACY_WAS_LOADED=1
fi
SERVICES_TOUCHED=1
bootout_and_wait "$LEGACY_LABEL"
bootout_and_wait "$LABEL"
if ! bootstrap_with_retry "$PLIST" "$LABEL"; then
  echo "Error: LaunchAgent $LABEL failed to register; rolling back" >&2
  exit 1
fi

# The canonical job is confirmed loaded. Only now retire the legacy path,
# preserving its exact bytes in a unique, recoverable migration archive.
if [ -f "$LEGACY_PLIST" ]; then
  LEGACY_ARCHIVE="$(mktemp "${LEGACY_PLIST}.migrated.$(date -u +%Y%m%dT%H%M%SZ).XXXXXX")"
  mv -f "$LEGACY_PLIST" "$LEGACY_ARCHIVE"
fi
TRANSACTION_ACTIVE=0
trap - EXIT
cleanup_backups

note "reindex schedule: loaded every ${INTERVAL}s via $LABEL (aicx: $AICX_BIN)"
if [ -n "$LEGACY_ARCHIVE" ]; then
  note "legacy schedule archived: $LEGACY_ARCHIVE"
fi
note "logs: $LOG_DIR/aicx-reindex.{out,err}.log"
