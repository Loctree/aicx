#!/usr/bin/env bash
# Compatibility wrapper: the single hooks home is tools/git-hooks (core.hooksPath).
exec bash "$(dirname "$0")/git-hooks/install.sh" "$@"
