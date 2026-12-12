# Security Policy

## Reporting a vulnerability

Private vulnerability reporting is currently unavailable for this repository.
Do **not** publish exploit details in a public issue.

Open a GitHub issue asking for a private contact channel. Do not include
vulnerability details in that issue; the project will reply with a private
channel. Then send the affected version (`--version`), deployment mode
(binary/systemd/Docker), relevant configuration with secrets removed, and the
smallest reproducer.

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
  systemd-managed or read-only deployments. Where it is allowed (self-managed
  foreground process), it replaces the binary and exits with code 10; nothing
  restarts the service, so the operator or a custom supervisor must start it
  again.
