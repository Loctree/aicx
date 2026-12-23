# Shell installer

Use the [installation guide](../docs/install-paths.md) to choose between
the npm package, a downloaded release and an unpacked bundle.

The release installer checks the downloaded archive against its adjacent
SHA-256 file before extraction. It installs both `aicx` and `aicx-mcp`.
Check which copies your shell resolves with

```bash
which -a aicx
which -a aicx-mcp
aicx --version
aicx-mcp --version
```

The shell installer checks for duplicate installations and may ask for
confirmation. To inspect its proposed cleanup without changing binaries
or configuration, run `AICX_INSTALL_MODE=release bash install.sh --dry-run`.
Review any newer or unrecognized versions it leaves in place.

The npm packages perform no automatic cleanup. Use `aicx config inspect --json`
to inspect the selected paths. See [embedding model options](EMBEDDERS.md)
to choose a local model independently of the binary installation.
