# Status

_Last updated: 2026-12-19_

## Done and verified locally

- Rust backend (agent + control) builds; `cargo test` (5 tests) and `clippy -D warnings` pass.
- Web UI builds (`tsc -b` + Vite) and was checked with headless Chrome screenshots: login, overview, merged compose-project log view, admin agents.
- End-to-end on one machine (control with local collection + one agent on 127.0.0.1:7443, rootless Docker):
  - Passkey registration via invite and sign-in with a software authenticator (`scripts/e2e/authn.mjs`); a used invite, a replayed assertion and cross-origin POSTs are rejected.
  - Live SSE stream through the agent: tail, stdout/stderr, ANSI, merged project view, container restart (`exited` → `running`, logs resume).
  - Killing and restarting the agent mid-stream: the stream reconnects and resumes with no lost or duplicated lines.
  - The agent rejects: no client cert, an agent cert used as a client cert (EKU), and a foreign self-signed cert.
  - Reissuing an agent cert makes the old one fail fingerprint pinning; restarting with the new env recovers.
  - Generated agent/control compose snippets pass `docker compose config`.
- nginx / LAN deployment: default `deploy/control/compose.yaml` publishes 127.0.0.1:8080 for a reverse proxy; `deploy/control/nginx.conf` example; SSE sends `X-Accel-Buffering: no`; `DRIFTWATCH_TAILNET` expands short agent names.

- OpenID Connect single sign-on (`src/control/oidc.rs`, `oidc/client.rs`; in-house client on `jsonwebtoken`, no `openidconnect` crate since 2026-12): `cargo test` runs the full flow against an in-process mock provider (ES256, RS256 and EdDSA ID tokens, client_secret_basic and _post, PKCE check, key rotation with JWKS refetch, every bad-claim case, discovery for another issuer, unreachable provider): unlinked identity rejected, linking from a passkey session and via invite, state and nonce mismatch, single-use flows, provider errors, the `DRIFTWATCH_PASSKEY_LOGIN` toggle, and opening a pre-SSO database. The passkey e2e script still passes with OIDC configured.

- Security baseline (2026-12): rustls on aws-lc-rs with X25519MLKEM768 on the agent links (tested), certificates from the ring-based release still handshake (fixtures in `src/pki/testdata`), `cargo audit -D warnings` clean and in CI, non-dumpable process, Rust 1.100.1.
- GitHub Actions: CI and the multi-arch (amd64 + arm64) image build pass; the image is on GHCR. (The parallel arch builds once raced on the shared cargo cache; the cache mount is now `sharing=locked`.)

- Usage stats (2026-12-19): CPU, memory, disk, network and uptime per machine and container. Checked against `docker stats`, `free` and `df` with the agent in a hardened container (uid 1001, no capabilities, read-only, shared network namespace) behind the docker-api nginx proxy. Also an older agent with the new control server, and a proxy that refuses `stats`. The amd64 and arm64 images build and start.

- Notifications through Switchboard and MCP (2026-12-19): unit and end-to-end tests (`cargo test`: rules, the engine against a fake Switchboard on loopback, the token and rule routes, the MCP endpoint with scoped keys). Also run live with rootless Docker: control with local collection plus an agent on 127.0.0.1, a fake Switchboard: log rules over the local socket and through the agent (exclude, stderr only, the quiet time's summary), a container exiting with code 1, the agent stopped and started (offline, back online), and every MCP tool through the agent's `/v1/logs/range`, with the key's machine and container scope. The Notifications and MCP pages were checked in headless Chrome.

## Not verified yet

- **Notifications against the real Switchboard** on the Pi (only a fake one was used), and the rule and key dialogs in a real browser (only the pages' first view was screenshotted).

- **Usage stats on the Pi and the Oracle servers**: CPU names on arm64 come from a table (unit tested), and host network through the `/sys` mounts has only been checked on the Pi with a throwaway container (2026-12-19).

- **Running the image on a real arm64 machine** (e.g. a Raspberry Pi).
- **Real Tailscale deployment**: sidecar networking, MagicDNS resolution via `DRIFTWATCH_DNS=100.100.100.100`, and Tailscale Serve have not been run on real machines.
- **Real browser passkeys** (Touch ID / Windows Hello / phone): only the software authenticator was tested.
- **nginx in front of the UI**: the config example has not been run.

- **Single sign-on against a real provider** (e.g. Pocket ID) and in real browsers: only the mock provider was tested.

## Ideas / open items

- Optional: support several UI origins (e.g. LAN nginx *and* Tailscale) — passkeys are bound to a single RP id today.
- Optional: docker events stream instead of polling the container list every 10 s.
- Optional: light theme; regex filter in the log viewer.
