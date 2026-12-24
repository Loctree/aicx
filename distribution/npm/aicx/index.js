#!/usr/bin/env node

const { execFileSync, spawnSync } = require("child_process");
const {
  existsSync,
  lstatSync,
  readFileSync,
  readlinkSync,
  realpathSync,
  renameSync,
  symlinkSync,
  unlinkSync,
  writeFileSync,
} = require("fs");
const { homedir } = require("os");
const { dirname, isAbsolute, relative, sep } = require("path");

// One entry per published platform package. The key is the npm package suffix;
// `label` is what a human sees when the wrapper refuses an unsupported host.
const PLATFORM_PACKAGES = Object.freeze({
  "darwin-arm64": Object.freeze({
    name: "@loctree/aicx-darwin-arm64",
    label: "macOS arm64 (Apple Silicon)",
  }),
  "darwin-x64": Object.freeze({
    name: "@loctree/aicx-darwin-x64",
    label: "macOS x64 (Intel)",
  }),
  "linux-arm64-gnu": Object.freeze({
    name: "@loctree/aicx-linux-arm64-gnu",
    label: "Linux arm64 (glibc)",
  }),
  "linux-x64-gnu": Object.freeze({
    name: "@loctree/aicx-linux-x64-gnu",
    label: "Linux x64 (glibc)",
  }),
  "win32-x64-gnu": Object.freeze({
    name: "@loctree/aicx-win32-x64-gnu",
    // The legacy npm package key ends in gnu, but its payload is the MSVC build.
    label: "Windows x64",
  }),
});

const RELEASES_URL = "https://github.com/Loctree/aicx/releases";
const ISSUES_URL = "https://github.com/Loctree/aicx/issues";

const BINARY_FILENAMES = Object.freeze({
  aicx: process.platform === "win32" ? "aicx.exe" : "aicx",
  "aicx-mcp": process.platform === "win32" ? "aicx-mcp.exe" : "aicx-mcp",
});

// The wrapper cannot run on this host. Carries the exit code the CLI shims use
// so the refusal is a clean stderr message, not a Node stack trace.
class AicxPlatformError extends Error {
  constructor(message, options) {
    super(message, options);
    this.name = "AicxPlatformError";
    this.exitCode = 1;
  }
}

// Node's diagnostic report exposes glibcVersionRuntime only on glibc hosts, so
// its absence on Linux means a non-glibc libc (musl on Alpine). `ldd --version`
// is the fallback for runtimes where the report is unavailable.
function detectLinuxLibc() {
  try {
    const header = process.report && process.report.getReport().header;
    if (header) return header.glibcVersionRuntime ? "glibc" : "musl";
  } catch (error) {
    // Fall through to the ldd probe.
  }
  try {
    const lddVersion = spawnSync("ldd", ["--version"], { encoding: "utf8" });
    const output = `${lddVersion.stdout || ""}\n${lddVersion.stderr || ""}`;
    return output.includes("musl") ? "musl" : "glibc";
  } catch (error) {
    return "glibc";
  }
}

function describeHost(host = {}) {
  const platform = host.platform || process.platform;
  const arch = host.arch || process.arch;
  const libc = host.libc || (platform === "linux" ? detectLinuxLibc() : null);
  return { platform, arch, libc };
}

// Pure mapping from a host description to the npm package suffix. Every host
// gets a key; only keys present in PLATFORM_PACKAGES have a published binary.
function platformKeyFor({ platform, arch, libc }) {
  const normalizedArch = arch === "aarch64" ? "arm64" : arch;
  if (platform === "linux") {
    return `${platform}-${normalizedArch}-${libc === "glibc" ? "gnu" : libc || "unknown"}`;
  }
  if (platform === "win32") {
    return `${platform}-${normalizedArch}-gnu`;
  }
  return `${platform}-${normalizedArch}`;
}

function getPlatformKey(host) {
  return platformKeyFor(describeHost(host));
}

function supportedPlatformsText() {
  const width = Math.max(...Object.keys(PLATFORM_PACKAGES).map((key) => key.length));
  return Object.entries(PLATFORM_PACKAGES)
    .map(([key, pkg]) => `  - ${key.padEnd(width)}  ${pkg.label}  (${pkg.name})`)
    .join("\n");
}

function hostLines(host, platformKey) {
  return (
    `  platform: ${host.platform}\n` +
    `  arch:     ${host.arch}\n` +
    `  libc:     ${host.libc || "n/a"}\n` +
    `  key:      ${platformKey}\n`
  );
}

function unsupportedPlatformMessage(host, platformKey) {
  return (
    `[aicx] no prebuilt aicx binary is published for this platform.\n` +
    hostLines(host, platformKey) +
    `Supported platforms:\n${supportedPlatformsText()}\n` +
    `Release archives: ${RELEASES_URL}\n` +
    `Need this platform? Open an issue: ${ISSUES_URL}\n`
  );
}

function missingPlatformPackageMessage(host, platformKey, packageName) {
  return (
    `[aicx] ${packageName} is not installed or cannot be resolved.\n` +
    hostLines(host, platformKey) +
    `npm skips optionalDependencies under --omit=optional / --no-optional, after a\n` +
    `failed optional install, or when the lockfile was created on another platform.\n` +
    `Reinstall with optional dependencies: npm install --include=optional @loctree/aicx\n` +
    `Release archives: ${RELEASES_URL}\n` +
    `Report a problem: ${ISSUES_URL}\n`
  );
}

function getPlatformPackageName() {
  return getPlatformPackage().name;
}

function getPlatformPackage(hostOverride) {
  const host = describeHost(hostOverride);
  const platformKey = platformKeyFor(host);
  const platformPackage = PLATFORM_PACKAGES[platformKey];
  if (!platformPackage) {
    throw new AicxPlatformError(unsupportedPlatformMessage(host, platformKey));
  }
  return { ...platformPackage, key: platformKey, host };
}

function getBinaryFileName(binaryName) {
  const binaryFileName = BINARY_FILENAMES[binaryName];
  if (!binaryFileName) {
    throw new Error(`Unsupported binary: ${binaryName}. Expected "aicx" or "aicx-mcp".`);
  }
  return binaryFileName;
}

function resolvePlatformPackageRoot(packageName, searchRoot = __dirname) {
  const manifestPath = require.resolve(`${packageName}/package.json`, {
    paths: [searchRoot],
  });
  return realpathSync(dirname(manifestPath));
}

function assertContainedPath(rootPath, candidatePath) {
  const rel = relative(rootPath, candidatePath);
  if (rel === "" || rel === ".." || rel.startsWith(`..${sep}`) || isAbsolute(rel)) {
    throw new Error(`Resolved binary path escapes package root: ${candidatePath}`);
  }
}

function resolvePlatformBinaryPath(packageRoot, binaryFileName) {
  const allowedBinaryNames = new Set(Object.values(BINARY_FILENAMES));
  if (!allowedBinaryNames.has(binaryFileName)) {
    throw new Error(`Refusing unexpected platform binary name: ${binaryFileName}`);
  }

  // binaryFileName is a member of the closed allowlist above. Keep the final
  // path construction literal so static security analyzers can prove that no
  // untrusted path segment reaches the filesystem.
  let binaryPath;
  if (binaryFileName === "aicx") {
    binaryPath = `${packageRoot}${sep}bin${sep}aicx`;
  } else if (binaryFileName === "aicx-mcp") {
    binaryPath = `${packageRoot}${sep}bin${sep}aicx-mcp`;
  } else if (binaryFileName === "aicx.exe") {
    binaryPath = `${packageRoot}${sep}bin${sep}aicx.exe`;
  } else {
    binaryPath = `${packageRoot}${sep}bin${sep}aicx-mcp.exe`;
  }
  assertContainedPath(packageRoot, binaryPath);
  return binaryPath;
}

function getBinaryPath(binaryName) {
  const platformPackage = getPlatformPackage();
  const packageName = platformPackage.name;
  const resolvedBinaryName = getBinaryFileName(binaryName);
  let packageRoot;

  try {
    packageRoot = resolvePlatformPackageRoot(packageName);
  } catch (error) {
    throw new AicxPlatformError(
      missingPlatformPackageMessage(platformPackage.host, platformPackage.key, packageName),
      { cause: error }
    );
  }

  const binaryPath = resolvePlatformBinaryPath(packageRoot, resolvedBinaryName);

  if (!existsSync(binaryPath)) {
    throw new AicxPlatformError(
      `[aicx] ${binaryName} binary not found at ${binaryPath}.\n` +
      `The ${packageName} package is present but its payload is incomplete.\n` +
      `Reinstall with optional dependencies: npm install --include=optional @loctree/aicx\n` +
      `Release archives: ${RELEASES_URL}\n` +
      `Report a problem: ${ISSUES_URL}\n`
    );
  }

  const realPackageRoot = realpathSync(packageRoot);
  const realBinaryPath = realpathSync(binaryPath);
  assertContainedPath(realPackageRoot, realBinaryPath);

  return realBinaryPath;
}

function npmPrefixOwnerForBinary(binaryPath) {
  const normalized = String(binaryPath);
  const marker = `${sep}node_modules${sep}@loctree${sep}`;
  const idx = normalized.indexOf(marker);
  if (idx === -1) {
    return null;
  }
  const rawPrefix = normalized.slice(0, idx);
  if (!rawPrefix) {
    return null;
  }
  try {
    return realpathSync(rawPrefix);
  } catch (error) {
    return rawPrefix;
  }
}

function isManagedNpmBinaryTarget(targetPath) {
  const normalized = String(targetPath).replace(/\\/g, "/");
  return (
    normalized.includes("/node_modules/@loctree/aicx-") &&
    normalized.endsWith("/bin/aicx")
  );
}

// Keep the macOS LaunchAgent's stable symlink (~/.aicx/bin/aicx) pointing at
// the currently installed npm platform binary across `npm install -g` upgrades
// within the owning npm prefix, even when npm shifts nested/hoisted layouts.
// A different npm prefix never hijacks a live symlink; a dangling symlink
// left behind after the previous owning prefix was removed is repaired cleanly.
function syncManagedLaunchAgentLink(binaryPath) {
  if (process.platform !== "darwin") {
    return;
  }
  const linkDir = `${homedir()}${sep}.aicx${sep}bin`;
  const linkPath = `${linkDir}${sep}aicx`;
  const ownerPath = `${linkDir}${sep}aicx.owner`;
  try {
    if (!lstatSync(linkPath).isSymbolicLink()) {
      return;
    }
    const currentTarget = readlinkSync(linkPath);
    if (currentTarget === binaryPath) {
      return;
    }
    if (!isManagedNpmBinaryTarget(currentTarget)) {
      return;
    }
    const runningOwner = npmPrefixOwnerForBinary(binaryPath);
    let recordedOwner = null;
    try {
      const rawOwner = readFileSync(ownerPath, "utf8").trim();
      if (rawOwner) {
        recordedOwner = rawOwner;
      }
    } catch (error) {
      // Fall back to inferring owner from the existing symlink target.
    }
    if (!recordedOwner) {
      recordedOwner = npmPrefixOwnerForBinary(currentTarget);
    }
    const linkIsLive = existsSync(linkPath);
    if (linkIsLive && recordedOwner && runningOwner && recordedOwner !== runningOwner) {
      return;
    }
    const tmpPath = `${linkDir}${sep}.aicx.link.${process.pid}`;
    try {
      unlinkSync(tmpPath);
    } catch (error) {
      // No stale temp link to clean up.
    }
    symlinkSync(binaryPath, tmpPath);
    renameSync(tmpPath, linkPath);
    if (!linkIsLive && runningOwner) {
      const tmpOwner = `${linkDir}${sep}.aicx.owner.${process.pid}`;
      try {
        unlinkSync(tmpOwner);
      } catch (error) {
        // No stale temp owner file to clean up.
      }
      writeFileSync(tmpOwner, `${runningOwner}\n`, "utf8");
      renameSync(tmpOwner, ownerPath);
    }
  } catch (error) {
    // Missing symlink or unwritable home must never block the CLI.
  }
}

function execBinary(binaryName, args = [], options = {}) {
  const binaryPath = getBinaryPath(binaryName);
  if (binaryName === "aicx") {
    syncManagedLaunchAgentLink(binaryPath);
  }
  const execOptions = {
    stdio: "inherit",
    ...options,
  };

  try {
    return execFileSync(binaryPath, args, execOptions);
  } catch (error) {
    const failure = childFailureExit(error);
    if (failure) {
      if (failure.line) process.stderr.write(failure.line);
      process.exit(failure.code);
    }
    throw error;
  }
}

// Node sets status to null when the child dies by signal, and process.exit(null)
// is exit 0. macOS 27 reports a rejected Mach-O as SIGKILL with no stdio.
function childFailureExit(error) {
  if (!error || typeof error !== "object") return null;
  if (error.signal) {
    const signalNumber = require("os").constants.signals[error.signal];
    const code = Number.isInteger(signalNumber) ? 128 + signalNumber : 1;
    const signatureNote = error.signal === "SIGKILL" ? " (code signature invalid)" : "";
    return {
      code,
      line: `[aicx] native binary died from signal ${error.signal}${signatureNote}\n`,
    };
  }
  if (typeof error.status === "number") {
    return { code: error.status, line: "" };
  }
  return null;
}

function plistHost(plist) {
  const text = String(plist);
  const marker = "<string>--host</string>";
  const pos = text.indexOf(marker);
  if (pos === -1) return "";
  const after = text.slice(pos + marker.length).trimStart();
  if (!after.startsWith("<string>")) return "";
  const end = after.indexOf("</string>");
  if (end === -1) return "";
  const value = after.slice("<string>".length, end);
  return value.includes("<") ? "" : value;
}

// Secret-bearing environment keys never belong in a service unit; aicx loads
// them from <AICX_HOME>/secrets.env instead. Mirrors the Rust contract check.
const SECRET_ENV_SUFFIXES = ["API_KEY", "TOKEN", "SECRET", "PASSWORD"];

function isSecretEnvKey(key) {
  const upper = String(key).toUpperCase();
  return SECRET_ENV_SUFFIXES.some(
    (suffix) => upper === suffix || upper.endsWith(`_${suffix}`),
  );
}

function plistEnvironmentKeys(plist) {
  const text = String(plist);
  const envKey = "<key>EnvironmentVariables</key>";
  const keyPos = text.indexOf(envKey);
  if (keyPos === -1) return [];
  const afterKey = text.slice(keyPos + envKey.length).trimStart();
  if (!afterKey.startsWith("<dict>")) return [];
  const dictEnd = afterKey.indexOf("</dict>");
  if (dictEnd === -1) return [];
  const dictBody = afterKey.slice("<dict>".length, dictEnd);
  const keys = [];
  let cursor = 0;
  while (cursor < dictBody.length) {
    const start = dictBody.indexOf("<key>", cursor);
    if (start === -1) break;
    const valueStart = start + "<key>".length;
    const end = dictBody.indexOf("</key>", valueStart);
    if (end === -1) break;
    const candidate = dictBody.slice(valueStart, end);
    if (!candidate.includes("<")) {
      keys.push(candidate);
    }
    cursor = end + "</key>".length;
  }
  return keys;
}

// A migrated LaunchAgent is the loopback reader: host is loopback, Bearer auth
// is always enforced (the retired --no-require-auth flag disqualifies the unit),
// no secret-named environment key is present, and the embedded writer is not
// enabled. The deprecated reader flag is optional because current binaries are
// reader-only by default.
function plistMatchesLoopbackContract(plist) {
  const host = plistHost(plist);
  const loopback = host === "127.0.0.1" || host === "localhost" || host === "::1";
  return (
    loopback &&
    !plist.includes("--no-require-auth") &&
    !plistEnvironmentKeys(plist).some(isSecretEnvKey) &&
    !plist.includes("--experimental-auto-refresh")
  );
}

function execBinarySync(binaryName, args = []) {
  const binaryPath = getBinaryPath(binaryName);

  try {
    return execFileSync(binaryPath, args, { encoding: "utf8" });
  } catch (error) {
    if (error.stdout) {
      return error.stdout;
    }
    throw error;
  }
}

function execAicx(args = [], options = {}) {
  maybePrintRuntimeMigrationHint(args);
  return execBinary("aicx", args, options);
}

function maybePrintRuntimeMigrationHint(args = []) {
  if (process.platform !== "darwin" || args.includes("--repair-runtime")) {
    return;
  }
  const launchAgents = `${homedir()}${sep}Library${sep}LaunchAgents`;
  const plistPath = [
    `${launchAgents}${sep}com.loctree.aicx.mcp.plist`,
    `${launchAgents}${sep}io.vetcoders.aicx.mcp.plist`,
  ].find(existsSync);
  if (!plistPath) {
    return;
  }
  try {
    if (!plistMatchesLoopbackContract(readFileSync(plistPath, "utf8"))) {
      process.stderr.write(
        "[aicx] Background runtime needs a one-time migration: aicx doctor --repair-runtime\n"
      );
    }
  } catch (error) {
    // The native CLI remains authoritative. A best-effort hint must never
    // prevent a command from running because a plist became unreadable.
  }
}

function execAicxSync(args = []) {
  return execBinarySync("aicx", args);
}

function execAicxMcp(args = [], options = {}) {
  return execBinary("aicx-mcp", args, options);
}

function execAicxMcpSync(args = []) {
  return execBinarySync("aicx-mcp", args);
}

// CLI shims run through here so a platform refusal is a clean stderr message
// with a non-zero exit; programmatic callers of execAicx* still get the error.
function runCli(binaryName, args = []) {
  try {
    return binaryName === "aicx-mcp" ? execAicxMcp(args) : execAicx(args);
  } catch (error) {
    if (error instanceof AicxPlatformError) {
      process.stderr.write(error.message.endsWith("\n") ? error.message : `${error.message}\n`);
      process.exit(error.exitCode);
    }
    throw error;
  }
}

module.exports = {
  AicxPlatformError,
  PLATFORM_PACKAGES,
  execAicx,
  execAicxSync,
  execAicxMcp,
  execAicxMcpSync,
  getBinaryPath,
  getPlatformKey,
  getPlatformPackage,
  getPlatformPackageName,
  platformKeyFor,
  runCli,
  maybePrintRuntimeMigrationHint,
  npmPrefixOwnerForBinary,
  plistMatchesLoopbackContract,
  syncManagedLaunchAgentLink,
  childFailureExit,
  resolvePlatformBinaryPath,
  resolvePlatformPackageRoot,
};

if (require.main === module) {
  process.env.AICX_RUNTIME_BIN ||= process.argv[1];
  runCli("aicx", process.argv.slice(2));
}
