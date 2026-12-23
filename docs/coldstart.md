# Resume work in a project

### Lens 0 — Who am I

Choose the name used to address you in the project. Replace both placeholders
in the command below. The name filters messages and does not authenticate you.

### Lens 1 — Map

Run `aicx sessions list` and check the project and source paths before relying
on a summary. Run `aicx index status` to see which data is indexed.

### Lens 2 — Now

```text
aicx continuity show -p <org/repo> --as <name> -H 72 --for-inject
```

This requests a brief covering the last 72 hours. Read NOW for recent activity,
ADDRESSED TO for messages to your chosen name, and OPEN WORK for candidates
that may still need attention. Check SOURCES before acting on a claim.

### Lens 3 — What is red

Check INDEX HEALTH for incomplete coverage. If a session is missing, verify
its project and time window before refreshing with `aicx index`.
Run `aicx continuity show --help` for options. Contributors can use
`tools/dump_helps.sh` to export the help pages.
