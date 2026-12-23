# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in aicx, please report it responsibly.

**Do not open a public issue.**

### How to Report

- Use [GitHub Security Advisories](https://github.com/Loctree/aicx/security/advisories/new) to submit a private report.
- Alternatively, contact us directly at **security@loctree.com**.

### What to Include

- Description of the vulnerability.
- Steps to reproduce.
- Potential impact.

### Response Timeline

- **Acknowledgment:** within 72 hours of report.
- **Assessment:** we will evaluate severity and confirm the issue.
- **Fix:** a patch will be developed and tested before any public disclosure.
- **Disclosure:** coordinated with the reporter. No public disclosure before a fix is available.

## Supported Versions

Security fixes are applied to the latest release on the `main` branch.

## Auth Token Storage

AICX reads the HTTP token from `--auth-token`, then `AICX_HTTP_AUTH_TOKEN`,
then `AICX_HOME/auth-token` (normally `~/.aicx/auth-token`). If needed,
it generates a random 256-bit token and persists it before serving.
New files request mode `0600` on Unix or an owner and SYSTEM access
list on Windows. AICX accepts existing readable tokens, including validated
symlinks, and warns about shared access. It never writes through a token
symlink. Creating or repairing credentials requires a private lock.

## Dashboard HTTP Defense Model

The dashboard shell, sign-in pages and health checks are public. Dashboard
data requires a Bearer token or a valid session cookie. MCP HTTP requests
require the Bearer token. The server does not embed the master token in
links, pages or scripts.

Local dashboard visits to `localhost` redirect to the listener's numeric
loopback address before sign-in. One-time links use that address and port
because `localhost` can resolve to a different listener. A cookie saved
for `localhost` does not transfer to the numeric address.

On a loopback listener, a direct local visit can ask the server to open
a single-use link in its desktop browser. A visit from another site requires
a click first. The link expires after 30 seconds. On Linux, exchange also
requires a client socket owned by the server's user. A proxy can sometimes
trigger a browser launch, but the initiating HTTP response carries neither
the exchange code nor a new session. Token sign-in and successful code
exchange are the only ways to start a session.

The `HttpOnly`, `SameSite=Strict` cookie has path `/`. The server checks its
age and renews it on use after 15 days. It expires after 30 days without
renewal. Sessions survive browser closure and server restarts unless AICX
cannot store or trust a private `AICX_HOME/session-secret` and uses a
temporary process key. Signing out clears this browser's cookie. Rotating
the token or session secret invalidates all sessions on the next start.

Browsers also send the dashboard cookie to other ports on the same loopback
hostname or IP address, so only run trusted services there.

Loopback is the default. Binding beyond loopback requires authentication
and a non-local CORS policy. Mutations check the action header and the
Origin or Referer against the configured policy. Missing origins require
an explicit exception.

### Accepted risks (operator sign-off)

- **Auth token in process argv.** When the dashboard is started via the
  background-spawn path, `--auth-token` is passed as a child-process argument,
  so it is visible to other local users via `ps` / `/proc/<pid>/cmdline`. On a
  single-operator host this is accepted; on shared hosts prefer
  `AICX_HTTP_AUTH_TOKEN`.
- **Rate limiting is peer-IP, not proxy-aware.** The `/api/*` rate limiter
  buckets by peer IP. Behind a reverse proxy (nginx/Caddy) all clients share
  one bucket per proxy IP; proxy-aware limiting is a tracked follow-up.

---

Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders
