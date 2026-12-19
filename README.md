# Driftwatch

Live Docker logs from every machine you own, in one web UI, without exposing a single port to the internet.

- **One binary, two roles.** The same image runs as an **agent** (next to Docker on each server) or as the **control** server (web UI and configuration).
- **Private by design.** Everything travels over Tailscale. Control and agents also authenticate each other with **mutual TLS** using a private CA that the control server runs.
- **Nothing stored on agents.** An agent is configured entirely through environment variables. Logs are streamed on demand and never stored centrally.
- **Passkeys, or your own single sign-on.** The web UI has no usernames or passwords. Optionally, sign in through any OpenID Connect provider (Pocket ID, Authelia, Authentik, Keycloak, …).
- **Compose-aware.** Containers are grouped by compose project, and a whole project can be viewed as one merged, colour-tagged stream.
- **Usage at a glance.** CPU, memory, disk, network and uptime of every machine and every container.
- **linux/amd64 and linux/arm64** images are built by GitHub Actions.

```
 Browser ──HTTPS (nginx on LAN, or Tailscale Serve)──▶ control ──mTLS over Tailscale──▶ agent ──▶ /var/run/docker.sock
   passkey session                      │  SQLite: CA, agents,             (no state, env only)
                                        │  passkeys, sessions
                                        └──▶ local /var/run/docker.sock  (optional)
```

The control server opens connections to the agents; agents never connect out. An agent therefore only needs to be reachable on your tailnet, and the control server is the only place that holds configuration.

## Security model

| Concern | How it is handled |
| --- | --- |
| Network exposure | Agents listen only inside a Tailscale sidecar's network namespace and publish nothing on the host. The UI is served either by your own HTTPS reverse proxy (published only on `127.0.0.1:8080` for it) or on the tailnet with Tailscale Serve. |
| Agent ⇄ control trust | TLS 1.3 mutual auth with the hybrid post-quantum key exchange X25519MLKEM768 (rustls on aws-lc-rs; no OpenSSL). The control server is a CA. Agent certificates carry `serverAuth` and the SAN `<id>.agent.driftwatch`; the control certificate carries `clientAuth` and `control.driftwatch`. |
| Stolen agent credentials | An agent certificate cannot connect to other agents (wrong key usage and SAN). The control server also **pins each agent's certificate fingerprint**, so *Reissue certificate* revokes the old one immediately. |
| Web UI auth | WebAuthn passkeys (discoverable credentials, user verification required), and optionally OpenID Connect. Sessions are `HttpOnly`, `SameSite=Strict`, `__Host-` cookies. State-changing requests must come from the UI's own origin. |
| Single sign-on | Authorization code flow with PKCE (S256), `state` and `nonce`, as a confidential client. A small built-in client does discovery and the code exchange and checks the ID token with [`jsonwebtoken`](https://crates.io/crates/jsonwebtoken): the signature against the provider's JWKS (fetched again when a token names an unknown key ID), an algorithm allowlist (never `none`; HMAC only with the client secret), `iss`, `aud`, `azp`, `exp`, `nbf`, `iat`, `nonce` and `at_hash`. An identity is keyed by issuer and `sub`, never by email, and is only accepted once it has been **linked**, either from *Settings → Sign-in* while signed in or through an invite link; any other account at the provider gets "not linked" and no session. With `DRIFTWATCH_OIDC_AUTO_REGISTER=true` (off by default) an unknown identity is linked on its first sign-in instead, so **the provider decides who gets in**: limit the client to the right users or groups there. `DRIFTWATCH_OIDC_ALLOWED_GROUPS` adds a check of the ID token's `groups` claim on every sign-in. State, nonce and PKCE verifier stay on the server; the browser only holds an opaque, single-use flow id in a 10-minute `HttpOnly; SameSite=Lax` cookie (Lax so it survives the redirect back from the provider). |
| First sign-in | `docker exec -it driftwatch driftwatch invite` prints a single-use link valid for 30 minutes. It registers a passkey or, when single sign-on is configured, links your provider account. The command refuses to run unless it is attached to a terminal, so the link never lands in container logs. It also stays the way back in if you turn passkey sign-in off. |
| Docker access | Agents only issue `GET` requests (info, list, inspect, logs, stats). The socket is mounted read-only, but note that the Docker API itself is not read-only; use [docker-socket-proxy](https://github.com/Tecnativa/docker-socket-proxy) with `DRIFTWATCH_DOCKER=tcp://socket-proxy:2375` if you want that enforced. A proxy of your own must let through `/info`, `/containers/json` and `/containers/<id>/` `json`, `logs` and `stats`. |
| Secrets at rest | The control server's SQLite database (`/data/driftwatch.db`, mode 600) holds the CA key. Agent private keys are shown once and never stored by the control server. |

## Setup

### 1. Tailscale

In the [Tailscale admin console](https://login.tailscale.com/admin):

1. Enable **MagicDNS** (DNS page). Also enable **HTTPS certificates** if you want to serve the UI with Tailscale Serve instead of your own proxy.
2. Create an **auth key** (Settings → Keys). A reusable, tagged key is convenient for several machines.

### 2. Control server (e.g. a Raspberry Pi)

**Behind nginx on your LAN** (default, [deploy/control/compose.yaml](deploy/control/compose.yaml)):

```sh
mkdir driftwatch && cd driftwatch
# copy deploy/control/compose.yaml from this repo
echo "TS_AUTHKEY=tskey-auth-..." > .env
# set DRIFTWATCH_PUBLIC_URL in compose.yaml to the HTTPS URL nginx serves, e.g. https://logs.example.lan
docker compose up -d
docker exec -it driftwatch driftwatch invite
```

Then add an nginx site like [deploy/control/nginx.conf](deploy/control/nginx.conf). Things to know:

- **HTTPS is required.** Browsers only allow passkeys on HTTPS (or `localhost`), so `http://192.168.1.10` will not work. A certificate from a local CA, or from Let's Encrypt via a DNS challenge, is fine.
- **Passkeys are bound to the host name** in `DRIFTWATCH_PUBLIC_URL`, so always open the UI through that name.
- **Live streams are server-sent events.** Driftwatch sends `X-Accel-Buffering: no`, and the example config also turns off buffering and raises `proxy_read_timeout`.
- The UI port is published on `127.0.0.1:8080` of the host for nginx. If nginx runs in Docker, join the Tailscale container to nginx's network instead (see the comments in the compose file).

**Over Tailscale only**: use [deploy/control/compose.tailscale-serve.yaml](deploy/control/compose.tailscale-serve.yaml) with `DRIFTWATCH_PUBLIC_URL=https://driftwatch.<your-tailnet>.ts.net`. Tailscale Serve provides the HTTPS certificate.

Either way, Tailscale is what the control server uses to reach the agents. Open the link printed by `invite` and create your first passkey (or link single sign-on, see below). Because `DRIFTWATCH_LOCAL=true`, the control machine's own containers appear right away, with no second container needed.

### Single sign-on (optional)

Driftwatch can also sign you in through any OpenID Connect provider.

1. In your provider, create a **confidential** client (with a client secret) and register the redirect URL `<DRIFTWATCH_PUBLIC_URL>/api/auth/oidc/callback`, e.g. `https://logs.example.lan/api/auth/oidc/callback`. Driftwatch asks for the scopes `openid profile email` by default.
2. Set `DRIFTWATCH_OIDC_ISSUER`, `DRIFTWATCH_OIDC_CLIENT_ID` and `DRIFTWATCH_OIDC_CLIENT_SECRET` (see the commented lines in [deploy/control/compose.yaml](deploy/control/compose.yaml)). If the provider's certificate comes from a private CA, mount that CA's PEM file and point `DRIFTWATCH_OIDC_CA_FILE` at it.
3. Link your account: sign in with your passkey, open **Settings → Sign-in** and click **Link single sign-on**. On a fresh install, open the `invite` link and choose the single sign-on button instead of creating a passkey.
4. Optionally set `DRIFTWATCH_PASSKEY_LOGIN=false` so the login page only offers single sign-on. It only takes effect while an identity of the configured issuer is linked (or right away with auto-register on, see below), and `driftwatch invite` still works as a way back in.

By default only linked accounts can sign in: having an account at the provider is not enough.

**Letting the provider decide (auto-register).** Driftwatch has one shared account. With `DRIFTWATCH_OIDC_AUTO_REGISTER=true`, anyone who completes sign-in at the provider is linked to it on their first sign-in, with no invite or passkey needed, and shows up under *Settings → Sign-in*. That makes the provider's access settings the real gate: in Pocket ID, for example, restrict the client to an allowed user group. To have Driftwatch check as well, set `DRIFTWATCH_OIDC_ALLOWED_GROUPS` (e.g. `driftwatch-admins`). Driftwatch then requests the `groups` scope and refuses any sign-in, including by already linked accounts, whose ID token has none of those groups in its `groups` claim. Unlinking an account in *Settings → Sign-in* ends its sessions, but while auto-register is on it doesn't block that account: it is linked again the next time it signs in. Remove the person's access in the provider (or their group) to keep them out. Your existing passkeys, sessions, agents and CA are kept when you upgrade; the new tables are added on start.

### 3. Agents

In the UI go to **Settings → Agents → Add agent**. You get a `compose.yaml` and a `.env` (or a single inlined file) containing a fresh certificate for that machine. Copy them to the server, add your `TS_AUTHKEY`, and run `docker compose up -d`. The machine turns green within a few seconds.

## Configuration

All settings are environment variables (each also has a `--flag`; see `driftwatch --help`).

| Variable | Mode | Default | Description |
| --- | --- | --- | --- |
| `DRIFTWATCH_MODE` | both | `agent` | `agent` or `control` |
| `DRIFTWATCH_LISTEN` | agent | `0.0.0.0:7443` | mTLS listen address |
| `DRIFTWATCH_CA`, `DRIFTWATCH_CERT`, `DRIFTWATCH_KEY` | agent | – | PEM or base64 of PEM, issued by the control server |
| `DRIFTWATCH_DOCKER` | agent | `/var/run/docker.sock` | Unix socket path, `unix://…` or `tcp://host:port` |
| `DRIFTWATCH_PUBLIC_URL` | control | `http://localhost:8080` | URL you open in the browser. Passkeys are bound to its host name, and it must be `https` unless it is `localhost` |
| `DRIFTWATCH_HTTP_LISTEN` | control | `0.0.0.0:8080` | Web UI / API listen address |
| `DRIFTWATCH_DATA_DIR` | control | `/data` | SQLite location |
| `DRIFTWATCH_LOCAL` | control | `false` | Also read the local Docker socket |
| `DRIFTWATCH_LOCAL_NAME` | control | Docker host name | Display name of the local machine |
| `DRIFTWATCH_LOCAL_DOCKER` | control | `/var/run/docker.sock` | Docker endpoint for local collection |
| `DRIFTWATCH_DNS` | control | – | DNS server for agent names, e.g. `100.100.100.100` for MagicDNS |
| `DRIFTWATCH_TAILNET` | control | from public URL | Tailnet suffix for short agent names, e.g. `tail1234.ts.net` |
| `DRIFTWATCH_IMAGE` | control | `ghcr.io/moudoux/driftwatch:latest` | Image used in generated snippets |
| `DRIFTWATCH_POLL_INTERVAL` | control | `10` | Seconds between agent status polls |
| `DRIFTWATCH_OIDC_ISSUER` | control | – | OpenID Connect issuer URL (`https`). Single sign-on is off unless this is set. Endpoints come from `<issuer>/.well-known/openid-configuration` |
| `DRIFTWATCH_OIDC_CLIENT_ID` | control | – | Client ID registered with the provider (required with an issuer) |
| `DRIFTWATCH_OIDC_CLIENT_SECRET` | control | – | Client secret (required with an issuer) |
| `DRIFTWATCH_OIDC_SCOPES` | control | `openid profile email` | Scopes to request (space-separated); `openid` is always added |
| `DRIFTWATCH_OIDC_CA_FILE` | control | – | PEM file of extra CA certificates to trust for the issuer, in addition to the built-in public roots |
| `DRIFTWATCH_OIDC_BUTTON_LABEL` | control | `Sign in with SSO` | Label of the single sign-on button, e.g. `Sign in with Pocket ID` |
| `DRIFTWATCH_OIDC_AUTO_REGISTER` | control | `false` | `true` links an identity that isn't linked yet on its first sign-in and signs it in, so anyone the provider lets through gets in. Restrict access in the provider |
| `DRIFTWATCH_OIDC_ALLOWED_GROUPS` | control | – | Comma-separated group names. When set, every single sign-on (and auto-linking) needs at least one of them in the ID token's `groups` claim, and the `groups` scope is requested |
| `DRIFTWATCH_PASSKEY_LOGIN` | control | `true` | `false` hides passkey sign-in once a single sign-on identity is linked, or right away with auto-register on. Passkey registration through `invite` keeps working |
| `DRIFTWATCH_LOG` | both | `info` | Log filter, e.g. `debug` |

Short agent addresses such as `driftwatch-nas` are expanded with your tailnet domain, which is taken from `DRIFTWATCH_PUBLIC_URL` when that is a `*.ts.net` name. Behind nginx, set `DRIFTWATCH_TAILNET` (e.g. `tail1234.ts.net`) for that, or enter the agent's full `*.ts.net` name or its `100.x.y.z` address.

## Usage

The overview shows each machine's CPU, memory, disk, network and uptime. Click a machine for a sortable table of its containers, and open a container or compose project to see its usage above the logs.

- Usage is only collected while the UI is open, every 5 seconds. Nothing is stored, so there is no history.
- **Host network** needs two read-only mounts in the container, which the generated compose files have: `/sys/class/net:/host/sys/class/net:ro` and `/sys/devices:/host/sys/devices:ro`. They show the host's devices (hardware, MAC addresses, counters), not its processes or files. Only network cards are counted, so container traffic isn't counted twice. Everything else about the host works without a mount.
- **Host disk** is the file system Docker stores its data on. Other disks aren't shown.
- **Container CPU** is like `docker stats`: 100% is one core. **Memory** leaves out the page cache that can be dropped, and shows the limit if there is one.
- **Container disk** is what the container wrote to its own file system, refreshed every 5 minutes. Volumes and bind mounts aren't included.
- Containers that share a network (`network_mode: service:…`) report the same traffic. Containers on the host's network, or with none, have no numbers of their own.
- An agent from before this feature keeps working for logs, and the UI says it needs an update.

## Using the log viewer

- Click a container, or a compose project to merge all of its containers into one stream. Chips at the top show or hide individual containers.
- Press `/` to filter lines (matches are highlighted) and `Ctrl K` to filter the sidebar.
- Use the stdout/stderr toggle, timestamps, line wrap, pause, download and history size controls in the toolbar.
- Stopped and restarted containers show inline markers, and the stream resumes automatically. If an agent drops off, the stream reconnects and continues from the last line, without duplicates.
- ANSI colours are rendered. The newest 50,000 lines are kept in the browser.

## Development

Requirements: Rust 1.100 (`rust-toolchain.toml` pins 1.100.1; rustup installs it), a C compiler (AWS-LC and SQLite are built from source), Node 26 and pnpm.

```sh
# UI
cd web && pnpm install && pnpm dev            # http://localhost:5173, proxies /api to :8080

# Control server against the dev UI (passkeys work on localhost)
DRIFTWATCH_MODE=control DRIFTWATCH_DATA_DIR=./dev-data \
DRIFTWATCH_PUBLIC_URL=http://localhost:5173 DRIFTWATCH_LOCAL=true \
cargo run

# Release build with the UI embedded
(cd web && pnpm build) && cargo build --release

cargo test && cargo clippy --all-targets
scripts/audit.sh                              # cargo audit; any warning fails
```

For a rootless Docker setup, point `DRIFTWATCH_LOCAL_DOCKER` / `DRIFTWATCH_DOCKER` at `unix:///run/user/$UID/docker.sock`.

### Layout

```
src/
  main.rs          CLI entry: serve | invite | healthcheck | version
  agent.rs         agent mTLS server
  docker.rs        read-only Docker API client and log decoder
  host.rs          the machine's own CPU, memory, disk, network, boot time
  pki.rs           CA and certificate issuing, rustls configs
  control/
    mod.rs         control startup and state
    api.rs         JSON + SSE API
    auth.rs        sessions, invites, passkey ceremonies
    oidc.rs        OpenID Connect sign-in flow and identity linking
    oidc/client.rs discovery, JWKS, code exchange, ID token checks, issuer HTTP client
    webauthn.rs    passkey ceremonies on webauthn-rs (ES256 / ES384 / RS256)
    machines.rs    agent client, polling, resilient log streams
    usage.rs       rates from two usage samples
    db.rs          SQLite
    snippets.rs    generated compose files
web/               React + Vite + Tailwind UI (embedded into the binary)
deploy/            example compose files
```

## CI

- **CI** (`.github/workflows/ci.yml`): UI typecheck and build, `cargo fmt`, `clippy -D warnings`, tests, and `cargo audit -D warnings` (`scripts/audit.sh`).
- **Build & publish** (`.github/workflows/release.yml`): multi-arch image to GHCR on every push to `main` (`latest`, `sha-…`) and on `v*` tags (semver tags). Tags also create a GitHub release with `driftwatch-linux-amd64` / `-arm64` binaries. The Rust code is cross-compiled on the runner, so the arm64 build needs no emulation.

## License

[MIT](LICENSE)
