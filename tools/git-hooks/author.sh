# Shared by the two Bash message hooks. The subject supplies a validated
# lowercase alias. Keep personal addresses in Git configuration.
configure_commit_author() {
    local alias="$1" mode="$2" email
    authored_by_human=""
    authored_by=""
    session_trailers="$(git config --bool --get aicx.sessionTrailers 2>/dev/null || true)"
    email="$(git config --get "aicx.$alias.email" 2>/dev/null || true)"
    if [ "$mode" = manual ] || [ -n "$email" ]; then
        authored_by_human=1
        if [ -z "$email" ]; then
            email="$(git config --get user.email 2>/dev/null || true)"
        fi
        if ! [[ "$email" =~ ^[^@[:space:]\<\>\\]+@[^@[:space:]\<\>\\]+$ ]] ||
            [ "$email" = agents@vetcoders.io ]; then
            printf 'commit-msg: set user.email or aicx.%s.email to a personal address for the human lane\n' "$alias" >&2
            return 1
        fi
    else
        email=agents@vetcoders.io
    fi
    authored_by="$alias <$email>"
}
