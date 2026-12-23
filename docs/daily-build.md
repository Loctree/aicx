# AICX daily for Apple silicon

Run `make daily-build` from a trusted checkout in the logged-in Aqua
session. The checkout supplies the tooling. A fresh shallow clone of
Loctree/aicx main supplies the application, docs and build metadata.
The daily uses `NO_DEFAULT_FEATURES=1 FEATURES=app,cloud-embedder`.
In the current release workflow those flags are explicit on Windows.
The Mac job sets the slim label but inherits Cargo defaults.

Use the release host's existing Rust toolchain, Apple command line tools,
Homebrew Python 3.11+, GPG signing key and exported public
`LOCTREE_GPG_KEY_ID`. The usual release files in `~/.keys` must include
file-based notary credentials and the GPG passphrase. No login profile
fallback. Allow 12 GiB free on the mounted DragonTimeMachine volume and
2 GiB locally. Work under `build-cache/aicx-daily` is temporary.
The job uses three Cargo workers and nice +10.

Check `~/Library/Logs/aicx-daily.log` for the SHA, outcome and securityd
prompt count. A nonzero count across the machine fails the check even
if another app caused the prompt. The ZIP goes into iCloud Drive under
`_RELEASES/AICX/daily` after verification, beside a SHA-256 file and
`START.txt`. From that directory run `shasum -a 256 -c <zip-name>.sha256`.
ZIP notarization requires network access for Apple's ticket check.
Detached GPG signing runs in staging. Only the ZIP and SHA-256 travel
with the instructions.

The last successful SHA and ownership records live in
`~/Library/Application Support/Loctree/aicx-daily/history.json`.
Keep one publishing Mac. Retention covers its last three publications.
A lost receipt leaves unowned files alone. An unchanged SHA skips the
build, even if a recipient moved the ZIP.

## Scheduling

After a successful manual run, use a stable checkout containing these
tools and run `make install-daily` there. It renders and loads
`~/Library/LaunchAgents/com.loctree.aicx.daily.plist` for 05:30 local
time with the public key ID and the checkout working directory.
Use `make uninstall-daily` while idle to unload and remove it.
Neither command manages the reindex job.
