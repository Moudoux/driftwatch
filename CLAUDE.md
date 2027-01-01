# Driftwatch

Live Docker logs from many machines in one web UI. One Rust binary runs as an **agent** (next to Docker on each server) or as the **control** server (web UI, passkey and optional OpenID Connect auth, SQLite config, notifications through Switchboard, an MCP server for AI agents). The React UI in `web/` is embedded into the binary at build time. See README.md for the user-facing docs.

## Commands

```sh
cargo build                                   # build.rs creates a placeholder web/dist if the UI isn't built
cargo test                                    # unit tests: docker log decoder, PKI, WebAuthn round trip + pre-webauthn-rs passkeys, slugs, OIDC flow against a mock provider, DB upgrade, notification rules and engine against a fake Switchboard, host state parser with hostile input, host alerts over an outage and a restart, power control against a fake button, MCP endpoint and keys
cargo clippy --all-targets --locked -- -D warnings   # CI fails on any warning
cargo fmt --all --check                       # without --all it only checks the server
scripts/audit.sh                              # cargo audit -D warnings; CI fails on any advisory, unmaintained or yanked crate
(cd web && pnpm install && pnpm build)        # tsc -b + vite build -> web/dist (embedded by rust-embed)
(cd web && pnpm dev)                          # :5173, proxies /api to :8080
```

The repo is a Cargo workspace: the server at the root, libraries in `crates/`. They are default members, so the plain `cargo` commands cover all of them; the Dockerfile builds `-p driftwatch` only. A crate's tests alone: `cargo test -p driftwatch-client`.

Run `pnpm build` before `cargo build --release` when the UI changed, or the binary embeds a stale/placeholder UI.

## Architecture

- `src/main.rs`: CLI (`serve` default, `invite`, `healthcheck`, `version`); all config is env vars in `src/config.rs` (`DRIFTWATCH_*`, each also a flag).
- `src/agent.rs`: mTLS server (`/v1/info`, `/v1/containers`, `/v1/logs` NDJSON, `/v1/logs/range` one container's logs in a time range, filtered on the agent, for MCP; `/v1/stats` raw usage counters (`?containers=false`: the host's alone, without Docker), `/v1/sizes` container disk usage, `/v1/host` what the host's collector wrote). Only accepts client certs carrying the `control.driftwatch` SAN.
- `src/docker.rs`: read-only Docker Engine client over hyper (unix socket or tcp). `follow()` survives container restarts and resumes with `since`; `logs_range()` reads without following (`follow=0`, `since`/`until`) within a time budget.
- `src/filter.rs`: log line filters (`regex` crate, linear time, size-limited; literal unless `regex`) and container name globs, shared by the agent, notification rules and MCP keys.
- `src/host.rs`: the machine's CPU, memory, disk, boot time and CPU model from inside an unprivileged container (`/proc`, `statvfs("/")`). Host network counters need read-only binds of `/sys/class/net` and `/sys/devices` under `/host/sys`, since interfaces are per network namespace. Don't go back to binding `/proc/1/net/dev`: it works with rootless Docker here, but the Pi's rootful Docker (runc 1.5.3, kernel 6.12) fails to start the container. Test new mounts on rootful Docker before deploying.
- `src/hostwatch.rs`: the host collector's files (`DRIFTWATCH_HOST_STATE`: `state.json` and `beat`; format in docs/HOST-ALERTS.md): reading, limits, cleaning. Used by the agent, and by the control server for the local machine and to check agents' answers again.
- `src/pki.rs`: the control server's CA (rcgen) and rustls configs. Agent certs: SAN `<id>.agent.driftwatch`, EKU serverAuth. Control cert: EKU clientAuth, regenerated on every start.
- `src/control/`: `mod.rs` startup/state, `api.rs` JSON + SSE routes, `auth.rs` sessions/invites/passkey ceremonies, `oidc.rs` OpenID Connect flow + identity linking, `oidc/client.rs` the hand-written relying party (discovery, JWKS with refetch on unknown `kid`, PKCE S256, alg allowlist, ID token checks with `jsonwebtoken`) and issuer HTTPS client (hyper + rustls, webpki-roots plus `DRIFTWATCH_OIDC_CA_FILE`), `webauthn.rs` passkey ceremonies on webauthn-rs (discoverable sign-in, conversion of passkeys stored before webauthn-rs), `machines.rs` agent client + poller + reconnecting streams (`Registry::observe` hands every poll's outcome to the notifications), `outbound.rs` the HTTPS client for the issuer and Switchboard, `notify/` notifications through Switchboard (`rules.rs` the stored rule specs, validation and Docker status parsing; `engine.rs` poll observations and followed logs into messages, cooldowns, matches held to leave out those an upgrade explains; `images.rs` the image each container was last seen with (`container_images`), for update rules; `mod.rs` the Switchboard client, settings in memory, the sender with retries and history (what waits is in `notify_queue`, and a restart sends what is under an hour old); `host.rs` host alerts, `outbox.rs` their stored sender; `routes.rs` `/api/notifications*`), `hosts.rs` `/api/machines/{id}/host` and `/api/host-logins*`, `db/host.rs` their tables, `power/` turning machines on and off (`mod.rs` the `Control` kinds, phases, when an action is refused, `/api/machines/{id}/power*`; `button.rs` the ESP8266 power button and its digest login), `mcp/` the MCP server (`mod.rs` `/mcp` JSON-RPC and bearer keys; `keys.rs` `Permissions` and `/api/mcp/keys*`; `tools.rs` the tools), `usage.rs` turns two raw samples into rates, `history.rs` the once-a-minute usage history (`usage_history` table, `/api/machines/{id}/history`), `db.rs` SQLite, `snippets.rs` generated compose files, `assets.rs` embedded UI + security headers.
- `crates/` (jobs, docs/JOBS.md): `driftwatch-proto` the messages on a job's control stream; `driftwatch-nfs` the fork of nfs3_server 0.12.1 (BSD-3, its README lists the changes: keep that list current), `answers.rs` the stored answers for repeated calls; `driftwatch-client` the library for submitters, so far `Files::dir` and its file server (`files/table.rs` handles, `files/folder.rs` every file operation, `files/tests/` an NFS client over in-memory streams that can repeat calls and hold one while it runs). The server part is public but hidden (`serve`), for tests with their own streams.
- `web/src/`: `App.tsx` (auth gate, live machine list over SSE from `/api/machines/events`), `components/MachinePage.tsx` (container table), `Usage.tsx` (usage cells) and `UsageHistory.tsx` (SVG graphs, colours `--series-1/2`), `components/LogViewer.tsx` (EventSource, batched ingest, incremental filtering), `components/admin/Admin.tsx` (Settings navigation and page titles), `Notifications.tsx` with `rules.tsx` (rule templates, summaries, validation) and `RuleDialog.tsx`, `Mcp.tsx`, `Scope.tsx` (machine and container pickers), `components/ui.tsx` (shared parts: use `Section`, `List`/`ListItem`, `Menu`, `ConfirmDialog`, `toast`, `Loading` rather than new ones; `ModalActions` stays in view while a dialog scrolls), `lib/virtual.ts` (append-optimised virtualizer), `index.css` (light/dark design tokens; use semantic classes like `bg-canvas`, `text-fg-muted`, `border-line`), `Sidebar.tsx`, `admin/*`, `lib/*`.

## Invariants (don't break these)

- **Agents are stateless**: env vars only (the private key can come from a read-only file, `DRIFTWATCH_KEY_FILE`), they write no files and have no database.
- **Live usage is sampled only while the UI is open** (`Registry::viewed`, 30 s timeout; an open `/api/machines/events` stream counts, and the UI closes it while the tab is hidden), so idle machines do no extra work. The one exception is the usage history: one host-only sample a minute per machine (`/v1/stats?containers=false`, no Docker calls), off with `DRIFTWATCH_USAGE_HISTORY_DAYS=0`. Agents send raw counters and the control server computes rates, which keeps agents stateless. New `HostInfo` fields need `#[serde(default)]` and new agent routes must tolerate a 404: agents and control server are upgraded separately.
- **Notifications are one shared set** (token, switches, rules), like agents: there are no separate users. The address is only `DRIFTWATCH_SWITCHBOARD_URL`; only `POST /api/v1/notify` goes there, redirects aren't followed, and the token is never sent back to the browser (its last four characters are). Token bodies are parsed without serde messages, which could quote them. Machine and container rules come from the poller, which runs whether the UI is open or not; log rules follow logs only for running containers an enabled rule covers, and only while notifications are active, so idle machines without log rules do no extra work.
- **MCP is read only and scoped per key.** `/mcp` reads only `Authorization: Bearer dwmcp_…` (never cookies) and refuses a foreign `Origin`. Keys are stored as SHA-256 and expire; every tool checks the key's machines and container patterns, and answers for what is out of scope as if it didn't exist. An unreadable `permissions` means nothing, never everything. A new tool needs a permission switch if it reads more than state. Log line text is untrusted program output; the server's instructions say so.
- **Host data is untrusted and stays out of MCP.** A compromised server can write it, and whoever tries to log in chooses the user name. It is cleaned by `hostwatch` (characters are replaced, never dropped, so a name can't turn into an approved one) and goes into notifications only through `notify::host::plain`. It isn't in `Status`/`MachineView`; MCP leaves out host rules and `notify_log` rows marked in `notify_log_host`. MCP can also read Driftwatch's own container logs, so never log a login, address, key or a host alert's text.
- **A host alert is stored in the same transaction as the read position** (`Db::host_tx`, `notify::host::process`) and leaves `notify_outbox` only on Switchboard's 202: twice after a crash, never not at all. Don't send host alerts through `Notifier::queue`.
- **Power actions check the state first and never repeat.** A power button does the same for "on" and "off", so `power::refusal` decides from `Machine::presence`, asked right before the press. A press is sent again only after a 401 (the ESP keeps one nonce, which any other request replaces), never after a timeout. Credentials (`machine_power.control`) don't go to the browser or into logs or errors, and MCP has no power tools.
- **A machine in a `power::Phase` is expected to be away**: no offline notification, none about its containers stopping and starting with it, not an error in the UI. Phases live in `Registry` and `power::spawn` stores them, so a restart doesn't report a machine that was turned off. Another way to control power is a new `Control` variant with its own module, and its fields in `PowerDialog.tsx`.
- **Only the user approves a login**, and user, key and address must all match. Judgement is on the control server; agents only pass the file on. A bad or missing file never takes a machine offline.
- **`/v1/logs/range` and `/v1/host` never answer 404**: the control server reads a 404 as an agent from before the route.
- **The job file server never follows a path by itself**: every access goes through `Tree::at` (`openat2` beneath the folder, no symlinks, then device, inode and creation time compared), and a call that changes something runs once (`answers.rs`), also when its stream broke. Its blocking calls run on tokio's blocking pool, so an app with a single-threaded runtime works.
- **Docker requests go through an allowlisting proxy** in the real deployment (`system-config/pi/files/home/stacks/docker-api/nginx.conf`). A new Docker API path must be added there, and its absence must not take a machine offline.
- **The control server initiates every connection** to agents; agents never dial out.
- **All control ⇄ agent traffic is TLS 1.3 mutual auth.** The control server also pins each agent's certificate fingerprint (`agents.fingerprint`), so reissuing revokes the old cert.
- **Web auth is passkeys, plus optional OpenID Connect.** No passwords or usernames. The first credential comes from `driftwatch invite` (a passkey, or linking an OIDC identity), which must refuse non-TTY output so links never reach container logs.
- **OIDC identities are keyed by (issuer, `sub`) and must be linked** (from settings while signed in, via an invite, or automatically on first sign-in when `DRIFTWATCH_OIDC_AUTO_REGISTER=true`, off by default) before they can sign in; never match by email. `DRIFTWATCH_OIDC_ALLOWED_GROUPS` gates every OIDC purpose on the `groups` claim. Flow secrets stay server-side; the browser holds only an opaque flow id in a `SameSite=Lax` cookie. The callback is a GET so the Origin check doesn't block it.
- **The schema only grows** (`CREATE TABLE IF NOT EXISTS`); upgrades must keep existing passkeys, sessions, agents and the CA.
- **Never print secrets to non-interactive output.** Agent private keys are shown once in the UI and never stored on the control server.
- State-changing API requests must pass the `Origin` check (`auth::origin_ok`). Cookies are `HttpOnly; SameSite=Strict` (`__Host-` prefix on https).
- WebAuthn RP id/origin come from `DRIFTWATCH_PUBLIC_URL`, which must be https unless it is localhost. The UI may sit behind nginx (default deploy) or Tailscale Serve.
- The log SSE stream sends `X-Accel-Buffering: no` for reverse proxies and ends with an `end` event so EventSource doesn't reconnect and replay.
- Container names, not ids, are used in UI routes, so compose-recreated containers keep their URL.
- TLS is rustls on **aws-lc-rs** everywhere (installed as the process default in `main.rs`), so X25519MLKEM768 is offered first; `pki.rs` tests prove the agent link negotiates it. No ring provider and no OpenSSL: `cargo tree -i ring --target all -e normal` and `cargo tree -i openssl-sys` must stay empty. aws-lc-sys is C, so builders need gcc for the target (the Dockerfile installs the cross gcc).
- **Passkeys stored by earlier releases must keep working.** Before webauthn-rs only the COSE key and counter were stored (`passkeys.public_key`, `sign_count`); webauthn-rs's `Passkey` JSON lives in `passkey_credentials`. A passkey without a row there is converted on its first sign-in, taking backup eligibility/state from that assertion (webauthn-rs rejects a BE change, and it was never stored). `src/control/testdata/legacy-passkeys` holds a database made by the old code; `webauthn.rs` tests sign in with it. Ed25519 and non-2048-bit RSA passkeys can't be verified by webauthn-rs 0.6 and are logged at startup.
- Certificates and keys issued by earlier releases must keep working: `src/pki/testdata` holds a CA, agent and control cert made by the ring-based release, and `pki.rs` tests handshake with them.
- The process is non-dumpable (`prctl(PR_SET_DUMPABLE, 0)` at startup).

## Dependencies

Several crates are newer majors than older training data: rcgen 0.14 (`Issuer`, feature `aws_lc_rs`), rand 0.10 (`rand::fill`), webauthn-rs 0.6 (RustCrypto through crypto-glue, no OpenSSL), jsonwebtoken 12 (feature `aws_lc_rs`), sha2 0.11, base64 0.23, axum 0.8 (`/{param}` routes), TypeScript 7, Vite 8, Tailwind 4, lucide-react 1.x. Read the source in `~/.cargo/registry/src/*/` before guessing an API.

- Every dependency has `default-features = false` with the features it needs listed. webauthn-rs has only `conditional-ui` (for `start_discoverable_authentication`; the UI sends an empty `allowCredentials`); serde_cbor_2 is the version webauthn-rs-core uses, to parse stored COSE keys with its own parser. aws-lc-rs is a dev-dependency for test signing keys (fake OpenID provider, software passkeys).
- `.cargo/audit.toml` may only ignore advisories without a fixed release, each with its reason (today: chrono, locked through serde_with but never built).
- No `openidconnect` / `oauth2` crates (they pulled an `rsa` with RUSTSEC-2023-0071 and the unmaintained `chrono`).
- Updates take releases more than 7 days old, except ones that fix an advisory or replace a yanked version.

## Testing end to end locally

The examples below assume **rootless Docker** (`unix:///run/user/$UID/docker.sock`; use `/var/run/docker.sock` otherwise). Without buildx, the Dockerfile can only be verified in GitHub Actions.

1. Start the control server with `DRIFTWATCH_MODE=control DRIFTWATCH_DATA_DIR=<scratch>/data DRIFTWATCH_HTTP_LISTEN=127.0.0.1:8080 DRIFTWATCH_LOCAL=true DRIFTWATCH_LOCAL_DOCKER=unix:///run/user/$UID/docker.sock`.
2. Create an invite through a fake TTY: `script -qc "target/release/driftwatch invite" /dev/null` (same env). The next step wants only the token at the end of its link.
3. `node scripts/e2e/authn.mjs http://localhost:8080 <inviteFile> <scratchDir>` registers a software passkey, signs in, and creates an agent. It writes `agent.env` and `cookie.txt` to the scratch dir; keep them out of the repo.
4. Start the agent with `agent.env` sourced, `DRIFTWATCH_MODE=agent DRIFTWATCH_LISTEN=127.0.0.1:7443` and the rootless socket.
5. `curl -N -H "Cookie: …" "localhost:8080/api/logs?machine=<id>&containers=<a,b>&tail=10"` to watch the stream.
6. Host alerts: set `DRIFTWATCH_HOST_STATE` to a directory with a hand-written `state.json` and a `beat` that a loop raises, `node scripts/e2e/switchboard.mjs 9400 <outFile>` as Switchboard, and `DRIFTWATCH_SWITCHBOARD_URL=http://127.0.0.1:9400`; any token that starts with `sb_good` works.
7. Power control: `node scripts/e2e/powerbutton.mjs 9500 <password>` is a stand-in button that prints its presses. To let a machine look off, set its agent's address to `192.0.2.1`: a stopped agent refuses connections, which counts as on.
8. `node scripts/e2e/shots.mjs <outDir> <cookieFile> "name|url|waitMs"` screenshots the UI with headless `google-chrome-stable`.

Stop test processes by PID: `pkill -f target/release/driftwatch` also matches the shell running it.

## Gotchas

- In Bash tool commands, compose's `$$` escaping inside heredocs trips the safety checker. Write such files with the Write/Edit tools.
- The sandboxed `node` can't start Chrome or see the session scratchpad: keep e2e files in `target/e2e`, start `google-chrome-stable --headless=new --remote-debugging-port=9333` separately first. Hash navigation doesn't reload the page, so use a fresh browser after a UI rebuild.
- `docker exec -it driftwatch driftwatch invite` relies on `/usr/local/bin` being on PATH in the distroless image.
- GHCR image names must be lowercase: `ghcr.io/moudoux/driftwatch`.

## Repo conventions

- GitHub: public `Moudoux/driftwatch`. Commit with the repo-local noreply email that is already configured (`git config user.email`).
- CI: `.github/workflows/ci.yml` (UI build, fmt, clippy, tests, `cargo audit` with a pinned cargo-audit), on pull requests and called by `release.yml`, which then builds and pushes the amd64+arm64 image on `main` and `v*` tags (tags also attach binaries to a release). A push to `main` then triggers system-config's `bump-image.yml`, which deploys the image to the Pi's control server; agents are updated by hand.
