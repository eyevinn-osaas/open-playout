# Security Policy

Fixes go to `main` and into the next release. Only the latest release is supported.

## Reporting a vulnerability

**Do not open a public GitHub issue for security vulnerabilities.** Use GitHub's private vulnerability reporting:
the **Security** tab of this repository, then **Report a vulnerability**. Include a description, steps to reproduce,
the potential impact and, optionally, a suggested fix.

## Scope and known design points

In scope: anything that lets a remote party stop or corrupt the SRT output, take over the control API or the WHEP
monitor without the token, leak credentials (control token, TAMS tokens, TURN secrets, SRT passphrase) through logs
or responses, or send credentials to an origin they were not meant for.

By design:
- `CONTROL_API_TOKEN` is optional. Without it the control API and `/whep` have no authentication and the server
  binds `0.0.0.0` by default. Protect the port with the platform gate or a network policy, or set the token.
- `GET /monitor` (the static viewer page), `/health`, `/ready`, `/version` and `/openapi.json` are open.
- The WHEP viewer page reads the token from the URL fragment (`#token=`); treat such URLs as secrets.
- There is one credential: the monitor page and the control API share `CONTROL_API_TOKEN`, so a monitor link carries
  control rights wherever no platform gate stands in front of the control routes. See "Who can reach what" in the
  README. On the Liivo block the gate protects `/playlist`, `/take`, `/cut`, `/status`, `/events` and `/openapi.json`;
  `/openapi.json` is open only when the server runs without a gate.
