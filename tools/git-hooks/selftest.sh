#!/bin/sh
# Exercise installed hooks in a throwaway repository without compiling or pushing.
set -eu

source_root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
test_root=$(mktemp -d "${TMPDIR:-/tmp}/aicx-hooks.XXXXXX")
trap 'rm -rf "$test_root"' EXIT HUP INT TERM
cd "$test_root"
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE GIT_CONFIG_COUNT GIT_CONFIG_PARAMETERS
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
git init -q -b main
git config user.name sample
git config user.email gardener@example.invalid
mkdir -p tools/git-hooks src bin
for hook in "$source_root"/tools/git-hooks/*; do
  [ -f "$hook" ] && cp "$hook" tools/git-hooks/
done
tools/git-hooks/install.sh >/dev/null
tools/git-hooks/install.sh >/dev/null
[ "$(git config --get core.hooksPath)" = tools/git-hooks ]
echo "ok install: repeatable hook configuration"

# A session or terminal in the environment must not identify a public commit.
export CODEX_THREAD_ID=sample-session CODEX_PID=12345 VC_SESSION_PID=1
export ATUIN_SESSION=fa000001-0000-7000-8000-000000000001 TERM_PROGRAM=iTerm2
message() {
  printf '[%s] test: label plots\n\nGive each plot a stable number.\n' "$1" >msg
}
validate() {
  tools/git-hooks/prepare-commit-msg msg message
  tools/git-hooks/commit-msg msg 2>/dev/null
  grep -Fxq "Authored-By: $1" msg
  grep -q '^time: ' msg
  if grep -Eq '^(session_id|session_pid|runtime):' msg; then
    echo "FAIL unexpected runtime metadata" >&2
    exit 1
  fi
}
message sample/manual
validate 'sample <gardener@example.invalid>'
git config aicx.sample.email plots@example.invalid
message sample/manual
validate 'sample <plots@example.invalid>'
message sample/editor
validate 'sample <plots@example.invalid>'
message codex/test
printf '\nsession_id: sample-session\nsession_pid: 12345\nruntime: terminal\n' >>msg
validate 'codex <agents@vetcoders.io>'
echo "ok commit: author selection and private runtime fields"

# Simulate a compilation failure and verify that both checks were invoked.
cat >bin/cargo <<'SH'
#!/bin/sh
echo "$*" >>cargo.log
[ "$1" = fmt ]
SH
chmod +x bin/cargo
export PATH="$test_root/bin:$PATH"
printf '%s\n' '[package]' 'name = "hook-test"' 'version = "0.1.0"' 'edition = "2021"' >Cargo.toml
printf '%s\n' 'fn main() {}' >src/main.rs
git add Cargo.toml src/main.rs
if tools/git-hooks/pre-commit >/dev/null 2>&1; then
  echo "FAIL cargo check failure ignored" >&2
  exit 1
fi
grep -Fxq 'fmt --all' cargo.log
grep -Fxq 'check --quiet' cargo.log
echo "ok commit: format and compile checks enforced"

# Simulate the input that Git sends to the hook. An unknown remote tip
# requires the full gate even if the working directory is clean.
cat >Makefile <<'MAKE'
fmt-check clippy test semgrep:
	@echo $@ >>checks.log
MAKE
check_tree() {
  tree=$(git write-tree)
  printf 'refs/heads/main %s refs/heads/main %s\n' "$tree" 1111111111111111111111111111111111111111 |
    tools/git-hooks/pre-push origin example.invalid
}
check_tree >/dev/null
[ "$(cat checks.log)" = "$(printf 'fmt-check\nclippy\ntest\nsemgrep')" ]
echo "ok push: all checks run for an unknown remote tip"

# Check the outgoing tree even if a different file is now on disk.
printf '/%s/%s/log\n' Users guest >example.txt
git add example.txt
printf 'local example\n' >example.txt
if check_tree >diagnostics 2>&1; then
  echo "FAIL invalid outgoing example accepted" >&2
  exit 1
fi
grep -Fxq 'example.txt:1' diagnostics
if grep -q guest diagnostics; then
  echo "FAIL diagnostic included example content" >&2
  exit 1
fi
echo "ok push: example check reads outgoing blobs"
