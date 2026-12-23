# Contributing to AICX

Start a branch from `main`. See [the development guide](AGENTS.md) for build
and test commands. Run `make git-hooks` from the repository root to activate
`tools/git-hooks` in this checkout.

## Commits

Use a lowercase alias and `manual` for a personal commit. An agent uses its
name and workflow instead. Write a short subject and an explanatory body.
The hook fills in the author and timestamp. A message before timestamping
looks like this.

```text
[sample/manual] fix: retain the selected search result

Keep the selection when a new page of results arrives.

Authored-By: sample <sample@example.invalid>
```

Personal commits use your Git `user.email`. Set an alias-specific address
with `git config aicx.sample.email sample@example.invalid`, replacing both
sample values. Keep session details out of public commits. Session trailers
are disabled by default.

## Checks and pull requests

Run `make hooks-test` and `make check`. The pre-push hook checks outgoing
examples, manifest portability, formatting and Semgrep. Rust or Cargo
changes also run Clippy and tests.

Open a pull request against [Loctree/aicx](https://github.com/Loctree/aicx)
on `main`. Include the user-visible change, how you tested it and any
limitations. Use synthetic examples in the description.
