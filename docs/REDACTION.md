# Secret redaction

AICX uses `src/redact.rs` to scrub conversation and retrieval text at output boundaries. The same redactor is available to the slim `loctree-consumer` library.

## Coverage

- Private key blocks and known service-account fields in JSON text.
- Bearer credentials in HTTP headers and quoted authorization fields.
- Scheme-qualified Basic Auth URLs for HTTP(S), PostgreSQL, MySQL, MariaDB, MongoDB, Redis, and AMQP. The password is replaced while the scheme, username, and host remain visible.
- OpenAI project keys, Anthropic API keys, generic `sk-` provider keys, and `xai-` keys. The more specific provider labels take precedence.
- Known GitHub, GitLab, Slack, AWS, Google, and Stripe credential formats, and JWTs that match the token pattern.
- Sensitive assignment names in shell, prose, code, and quoted JSON/YAML-style text. Key spelling can include underscores, hyphens, or camel case. Quoted values can include spaces, punctuation, and escaped quotes. Ordinary identifiers such as `cache_key` and `primary_key`, and environment-variable references such as `api_key_env`, are preserved.

Structured callers should use `redact_json_value` before serialization. It masks nonempty string values under sensitive keys and walks nested objects, arrays, and string leaves. Use `redact_secrets` for plain text and before truncating a display excerpt. Existing markers stay stable across repeated passes.

The `signal-v9-secret-redaction` generation invalidates earlier source parse cache entries. Catalog and legacy chunk reads scrub text before applying the caller's character limit. Previously published or exported files may still contain historical data until they are regenerated.

Redaction is best-effort. The regexes recognize credential formats and field names, so they may miss an opaque secret in unlabeled text or mask benign text that matches a credential pattern.
