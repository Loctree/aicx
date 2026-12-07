#!/bin/sh
set -eu

repo_root=$(git rev-parse --show-toplevel 2>/dev/null) || {
  echo "git-hooks install: not inside a Git repository" >&2
  exit 1
}
cd "$repo_root"

for hook in pre-commit pre-push commit-msg prepare-commit-msg build-hold.sh selftest.sh commit-msg-selftest.sh install.sh; do
  [ -f "tools/git-hooks/$hook" ] || {
    echo "git-hooks install: missing tools/git-hooks/$hook" >&2
    exit 1
  }
done

chmod +x tools/git-hooks/pre-commit tools/git-hooks/pre-push \
  tools/git-hooks/commit-msg tools/git-hooks/prepare-commit-msg \
  tools/git-hooks/build-hold.sh \
  tools/git-hooks/selftest.sh tools/git-hooks/commit-msg-selftest.sh \
  tools/git-hooks/install.sh
git config core.hooksPath tools/git-hooks

# Drop dangling symlinks left in .git/hooks by the retired tools/githooks
# symlink installer; core.hooksPath already overrides that directory.
for hook in pre-commit pre-push commit-msg prepare-commit-msg; do
  legacy=$(git rev-parse --git-path "hooks/$hook")
  if [ -L "$legacy" ]; then
    case "$(readlink "$legacy")" in
      *tools/githooks/*) rm -f "$legacy" ;;
    esac
  fi
done

configured=$(git config --get core.hooksPath)
[ "$configured" = "tools/git-hooks" ] || {
  echo "git-hooks install: core.hooksPath verification failed" >&2
  exit 1
}
echo "Repository hooks active: $configured"
