# Security Policy

This is an early version. Fixes go to `main`.

## Reporting a vulnerability

**Do not open a public GitHub issue for security vulnerabilities.** Use GitHub's private
vulnerability reporting: the **Security** tab of this repository, then **Report a vulnerability**.

## Scope and known design points

In scope: anything that lets a remote party stop or corrupt the outputs, use the control API without
the token, leak credentials (control token, SRT passphrase, stream ids) through logs or unauthenticated responses,
or make the renderer load code from an origin that is not allowed.

By design, and important before you deploy:

- **Graphics templates are code.** They run in Chromium without a sandbox, as the same user as the
  service. Load only templates you trust. Details in [docs/BLOCK.md](docs/BLOCK.md#template-isolation).
- The control API listens on `0.0.0.0`. `/status` and `/graphics` need `CONTROL_API_TOKEN` and are
  disabled without it. `/health`, `/ready`, `/version` and `/openapi.json` are open.
- `/monitor/data` returns the configured SRT addresses, passphrases and stream ids included, so
  that they can be copied from the monitor page. Whoever holds `CONTROL_API_TOKEN` can therefore
  receive the streams and, for a splice input, send into it. `/monitor` itself holds no data.
- There is no TLS; put the service behind a TLS terminating gateway.
- SRT is unencrypted unless the URL carries a `passphrase`.
