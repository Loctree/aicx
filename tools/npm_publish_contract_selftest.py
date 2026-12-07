#!/usr/bin/env python3
"""Static guardrails for the script-free npm publication workflow."""

import json
import subprocess
from pathlib import Path


ROOT = Path(__file__).parents[1]
WORKFLOW = ROOT / ".github/workflows/npm-publish.yml"
RELEASE_WORKFLOW = ROOT / ".github/workflows/release.yml"
WRAPPER = ROOT / "distribution/npm/aicx/package.json"
WRAPPER_TESTS = ROOT / "distribution/npm/tests/wrapper-platform.test.mjs"
PLATFORM_ROOT = ROOT / "distribution/npm/aicx/platform-packages"
PLATFORMS = ("darwin-arm64", "darwin-x64", "linux-arm64-gnu", "linux-x64-gnu", "win32-x64-gnu")
FORBIDDEN = ("preinstall", "install", "postinstall", "prepare")
SERVICE_INSTALLERS = (
    ROOT / "tools/install-mcp-service.sh",
    ROOT / "tools/install-mcp-service-linux.sh",
    ROOT / "tools/install-mcp-service.ps1",
)


def assert_script_free(path: Path) -> None:
    package = json.loads(path.read_text(encoding="utf-8"))
    scripts = package.get("scripts", {})
    for name in FORBIDDEN:
        if name in scripts:
            raise SystemExit(f"{path} contains forbidden lifecycle script {name}")


def main() -> None:
    assert_script_free(WRAPPER)
    for platform in PLATFORMS:
        assert_script_free(PLATFORM_ROOT / platform / "package.json")

    wrapper_source = (WRAPPER.parent / "index.js").read_text(encoding="utf-8")
    wrapper_readme = (WRAPPER.parent / "README.md").read_text(encoding="utf-8")
    if "aicx doctor --repair-runtime" not in wrapper_source:
        raise SystemExit("npm wrapper lost the script-free runtime migration hint")
    if "aicx doctor --repair-runtime" not in wrapper_readme:
        raise SystemExit("npm README lost the runtime migration command")
    if "plistMatchesLoopbackContract" not in wrapper_source:
        raise SystemExit("npm wrapper lost the loopback-contract migration check")
    if "childFailureExit" not in wrapper_source:
        raise SystemExit("npm wrapper lost the signal-death exit")
    if "process.exit(error.status)" in wrapper_source:
        raise SystemExit("npm wrapper still treats a null child status as an exit code")

    for installer in SERVICE_INSTALLERS:
        source = installer.read_text(encoding="utf-8")
        if "--experimental-auto-refresh" in source:
            raise SystemExit(f"{installer} still enables the embedded MCP writer")
        if "--no-auto-refresh" not in source:
            raise SystemExit(f"{installer} lost the explicit reader-only compatibility flag")

    hint = subprocess.run(
        [
            "node",
            "-e",
            r"""
const { plistMatchesLoopbackContract, childFailureExit } = require("./distribution/npm/aicx/index.js");
const loopbackReader = "<string>--host</string>\n<string>127.0.0.1</string>\n<string>--no-auto-refresh</string>\n";
const implicitReader = loopbackReader.replace("<string>--no-auto-refresh</string>\n", "");
const embeddedWriter = implicitReader + "<string>--experimental-auto-refresh</string>\n";
const legacyNoAuth = loopbackReader + "<string>--no-require-auth</string>\n";
const secretBearing = loopbackReader + "<key>EnvironmentVariables</key><dict><key>LIBRAXIS_API_KEY</key><string>x</string></dict>\n";
if (!plistMatchesLoopbackContract(loopbackReader)) process.exit(2);
if (!plistMatchesLoopbackContract(implicitReader)) process.exit(3);
if (plistMatchesLoopbackContract(embeddedWriter)) process.exit(4);
if (plistMatchesLoopbackContract(loopbackReader.replace("<string>127.0.0.1</string>", "<string>0.0.0.0</string>"))) process.exit(5);
if (plistMatchesLoopbackContract(legacyNoAuth)) process.exit(6);
if (plistMatchesLoopbackContract(secretBearing)) process.exit(9);
const killed = childFailureExit({ status: null, signal: "SIGKILL" });
if (!killed || killed.code === 0 || !killed.line.includes("code signature invalid")) process.exit(7);
const exited = childFailureExit({ status: 2, signal: null });
if (!exited || exited.code !== 2 || exited.line) process.exit(8);
""",
        ],
        cwd=ROOT,
        check=False,
        text=True,
    )
    if hint.returncode != 0:
        raise SystemExit(f"npm wrapper migration/signal contract failed ({hint.returncode})")

    # Platform map, manifest fences, and the loud stderr refusal on hosts
    # without a published binary (musl, win32-arm64, ...).
    platform_tests = subprocess.run(["node", "--test", str(WRAPPER_TESTS)], cwd=ROOT, check=False, text=True)
    if platform_tests.returncode != 0:
        raise SystemExit(f"npm wrapper platform tests failed ({platform_tests.returncode})")

    install_local = (ROOT / "distribution/npm/install-local.sh").read_text(encoding="utf-8")
    if "resign_linker_signed_macho" not in install_local or "codesign --force --sign -" not in install_local:
        raise SystemExit("install-local lost the linker-signed Mach-O re-sign")
    stage = (ROOT / "distribution/npm/stage-platform-package.mjs").read_text(encoding="utf-8")
    if "resignLinkerSignedDarwinBinary" not in stage or 'codesign", ["--force", "--sign", "-"' not in stage:
        raise SystemExit("stage-platform-package lost the linker-signed Mach-O re-sign")
    makefile = (ROOT / "Makefile").read_text(encoding="utf-8")
    if "codesign --force --sign -" not in makefile:
        raise SystemExit("release-binaries lost the ad-hoc codesign fallback")

    workflow = WORKFLOW.read_text(encoding="utf-8")
    required = (
        # Job markers first: the section splits below index on them, and a
        # missing marker must read as a lost contract, not an IndexError.
        "pack-platform-packages:",
        "pack-wrapper:",
        "publish-platform-packages:",
        "publish-wrapper:",
        "runs_on: macos-15",
        "runs_on: macos-15-intel",
        "runs_on: ubuntu-latest",
        "runs_on: ubuntu-24.04-arm",
        "runs_on: windows-latest",
        "stage-platform-package.mjs",
        "verify-metadata.mjs",
        "npm publish ./npm-package/*.tgz",
        "smoke-cold-install:",
        "@loctree/aicx-darwin-arm64",
        "@loctree/aicx-darwin-x64",
        "@loctree/aicx-linux-arm64-gnu",
        "@loctree/aicx-linux-x64-gnu",
        "@loctree/aicx-win32-x64-gnu",
        "npm@11.17.0",
        "install_mode: [normal, ignore-scripts]",
        'grep -qi "allow-scripts"',
        '"${bin_dir}/aicx" config inspect --json',
    )
    for contract in required:
        if contract not in workflow:
            raise SystemExit(f"npm publish workflow lost contract: {contract}")

    wrapper_job, cold_install_job = workflow.split("publish-wrapper:", 1)[1].split("smoke-cold-install:", 1)
    for job_name, job in (("publish-wrapper", wrapper_job), ("smoke-cold-install", cold_install_job)):
        for check in ('npm view "${package}@${RELEASE_VERSION}" dist.tarball', '--range 0-0 --output /dev/null "${tarball}"'):
            if check not in job:
                raise SystemExit(f"{job_name} lost the npm archive availability check: {check}")

    pack_platform = workflow.split("pack-platform-packages:", 1)[1].split("pack-wrapper:", 1)[0]
    pack_wrapper = workflow.split("pack-wrapper:", 1)[1].split("publish-platform-packages:", 1)[0]
    for job_name, job_source in (
        ("pack-platform-packages", pack_platform),
        ("pack-wrapper", pack_wrapper),
    ):
        if "ref: ${{ needs.verify.outputs.release_tag }}" in job_source:
            raise SystemExit(
                f"{job_name} must use the dispatched workflow revision so post-release fixes reach retries"
            )

    publish_tail = workflow.split("publish-platform-packages:", 1)[1]
    if "working-directory: distribution/npm/aicx/platform-packages" in publish_tail:
        raise SystemExit("publish jobs must consume prepacked tgz artifacts, not mutable directories")

    # release.yml creates the GitHub Release with GITHUB_TOKEN, and GitHub never
    # starts workflows from events made with that token, so `release: published`
    # alone leaves npm behind (v0.13.0, 2026-09-02). The chain must be explicit.
    if "workflow_call:" not in workflow:
        raise SystemExit("npm publish workflow must be callable from release.yml (workflow_call)")
    release_workflow = RELEASE_WORKFLOW.read_text(encoding="utf-8")
    if "uses: ./.github/workflows/npm-publish.yml" not in release_workflow:
        raise SystemExit("release.yml lost the npm-publish chain job")
    if "needs: [verify, github-release]" not in release_workflow:
        raise SystemExit("npm publish must run after the signed GitHub Release exists")
    # Every npm platform package needs a release asset built on its native
    # hosted runner; a missing leg would make the publish job 404 on download.
    for runner, target in (
        ("ubuntu-latest", "x86_64-unknown-linux-gnu"),
        ("ubuntu-24.04-arm", "aarch64-unknown-linux-gnu"),
        ("macos-15", "aarch64-apple-darwin"),
        ("macos-15-intel", "x86_64-apple-darwin"),
        ("windows-latest", "x86_64-pc-windows-msvc"),
    ):
        if f"runner: {runner}\n            target: {target}\n" not in release_workflow:
            raise SystemExit(f"release.yml lost the {target} build on {runner}")
    if "AICX_BUILD_TARGET: ${{ matrix.target }}.2.28" not in release_workflow:
        raise SystemExit("release.yml Linux legs lost the zigbuild glibc 2.28 floor")

    # npm trusted publishing (OIDC): the run authenticates itself, so no long-lived
    # token may appear, and both the publish jobs and the caller job must be able
    # to mint an id-token.
    if "NPM_TOKEN" in workflow or "NODE_AUTH_TOKEN" in workflow:
        raise SystemExit("npm publish workflow must not use a long-lived npm token (OIDC trusted publishing)")
    if workflow.count("id-token: write") < 2:
        raise SystemExit("both npm publish jobs must request id-token: write")
    if "npm-publish:" not in release_workflow:
        raise SystemExit("release.yml lost the npm-publish job marker")
    chain_job = release_workflow.split("npm-publish:", 1)[1]
    if "id-token: write" not in chain_job:
        raise SystemExit("release.yml npm-publish job must grant id-token: write to the reusable workflow")
    print("npm zero-lifecycle publish contract passed")


if __name__ == "__main__":
    main()
