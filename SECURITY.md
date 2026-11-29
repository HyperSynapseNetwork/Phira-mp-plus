# Security Policy

## Supported versions

Only the latest released minor version receives security fixes. Operators are
expected to run the newest release and to keep the host, PostgreSQL and the
WASM plugin set patched.

## Reporting a vulnerability

Please **do not** open a public issue for a security problem.

1. Use GitHub's private vulnerability reporting on
   `HyperSynapseNetwork/Phira-mp-plus` (Security → Report a vulnerability), or
2. Contact the maintainers privately with enough detail to reproduce:
   affected version (`--version`), deployment mode (binary/systemd/Docker),
   relevant configuration with secrets removed, and the smallest reproducer.

We aim to acknowledge reports within 72 hours and to publish a fixed release
plus an advisory for confirmed issues. Please give us reasonable time to ship a
fix before any public disclosure.

## Scope

In scope:

- the server binary and its HTTP/WebSocket/SSE/OpenUDS surfaces,
- the plugin host, WIT ABI, `phira-plugin-sdk` and bundled plugins,
- the deployment assets in `deploy/`, `Dockerfile`, `docker-compose.yml`,
- the auto-update download/replace path.

Out of scope:

- issues that require an already-compromised host or database,
- third-party plugins not maintained in this repository,
- denial of service from deployments that deliberately disable the documented
  rate limits and capacity gates.

## Hardening expectations

- `http_bind_address` defaults to `127.0.0.1`; expose it through a reverse
  proxy that sets the documented trusted-proxy configuration.
- Keep `allow_private_network` disabled for untrusted plugins. The plugin TCP
  and HTTP paths reject loopback/private/link-local/metadata targets unless an
  operator opts in.
- Back up PostgreSQL and the `data/` directory before upgrades. Auto-update
  refuses to downgrade and refuses in-place replacement inside containers,
  systemd-managed or read-only deployments.
- Sentry is opt-in (`SENTRY_DSN` or `sentry_dsn`) and never sends PII by
  default.
