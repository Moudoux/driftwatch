# Driftwatch

Live Docker logs from every machine you own, in one web UI, without exposing a single port to the internet.

- **One binary, two roles.** The same image runs as an **agent** (next to Docker on each server) or as the **control** server (web UI and configuration).
- **Private by design.** Everything travels over Tailscale. Control and agents also authenticate each other with **mutual TLS** using a private CA that the control server runs.
- **Nothing stored on agents.** An agent is configured entirely through environment variables. Logs are streamed on demand and never stored centrally.
- **Passkeys, or your own single sign-on.** The web UI has no usernames or passwords. Optionally, sign in through any OpenID Connect provider (Pocket ID, Authelia, Authentik, Keycloak, …).
- **Compose-aware.** Containers are grouped by compose project, and a whole project can be viewed as one merged, colour-tagged stream.
- **Usage at a glance.** CPU, memory, disk, network and uptime of every machine and every container, live, with graphs of each machine's CPU, memory and network over the last hour, day or week.
- **Notifications through [Switchboard](https://github.com/Moudoux/switchboard).** Rules for a machine going offline, a container crashing, restarting or turning unhealthy, or a log line matching some text, each with its own machines, containers and priority.
- **Host alerts (optional).** With a small collector on a server: unknown SSH logins, waiting updates, a needed restart and failed services.
- **Power control (optional).** Turn a machine on and off from its page, through a network power button.
- **Jobs (optional).** Run a container on a stronger machine, with a folder of yours mounted live, from the command line (`dw run`) or a Rust program.
- **MCP for AI agents.** Let an agent such as Claude read and search containers' logs to help you debug, with a scoped, expiring key. Read only.
- **linux/amd64 and linux/arm64** images are built by GitHub Actions.

```
 Browser ──HTTPS (nginx on LAN, or Tailscale Serve)──▶ control ──mTLS over Tailscale──▶ agent ──▶ /var/run/docker.sock
   passkey session                      │  SQLite: CA, agents,             (no state, env only)
                                        │  passkeys, sessions
                                        └──▶ local /var/run/docker.sock  (optional)
```

The control server opens connections to the agents; agents never connect out. The one exception is a [job](#jobs): its agent fetches the job's files from the control server over the LAN, at the address and with the token that came with the job. An agent therefore only needs to be reachable on your tailnet, and the control server is the only place that holds configuration.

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
| Jobs | Off until a machine is [set up for them](#jobs) and accepts them. Starting containers needs Docker's socket, which is as good as root, so a process of its own has it (`docker-jobs`): without a network, and the agent can only ask it for jobs. Job containers have no capabilities, no host paths and limits for CPUs, memory, processes and run time, which can be [lowered](#limits) for a machine or a key, and a firewall keeps them off your network. A job key (`dwjob_…`) can only submit jobs to its machines, and see and cancel its own; it is stored as SHA-256 and expires. The files of a running job pass through the control server, which doesn't store them. It does keep the end of each job's output, for people who are signed in. Who gets what if a part is compromised: [docs/JOBS.md](docs/JOBS.md#security). |
| Notifications | Only `POST /api/v1/notify` with the source's token goes to Switchboard, at the address in `DRIFTWATCH_SWITCHBOARD_URL` (https, or http only to loopback or a container name on the same Docker network). Redirects aren't followed. The token is kept in the database and never sent back to the browser, which sees its last four characters. A log rule can leave the line itself out of the notification. |
| Host alerts | The agent gets no access to the host for these: it reads two small files from a read-only mount, written by a collector you run there. Their content is treated as untrusted, bounded and cleaned on both sides. Which logins are approved is decided and stored on the control server, so a compromised server can't approve its own. Someone with root on a server can still stop or fake its collector. Host data isn't available through MCP. |
| Power control | Off until it is set up for a machine. The credentials of the power button are kept in the database and never sent back to the browser. A button on the LAN has no https, so the login is HTTP digest: the password itself doesn't cross the network, but someone who can change its traffic could still press it. MCP keys can't use it. |
| MCP | `POST /mcp` takes only a bearer key (`dwmcp_…`), never a cookie, and refuses a browser `Origin` other than the UI's own. Keys are stored as SHA-256, expire within a year, are scoped to machines and container name patterns, and have separate switches for logs (optionally only the last hours), usage and notifications. Every tool is read only. Each call is logged for 30 days, under *Settings → MCP access*. |
| Secrets at rest | The control server's SQLite database (`/data/driftwatch.db`, mode 600) holds the CA key, the Switchboard token and the power buttons' passwords. Agent private keys are shown once and never stored by the control server. |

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
3. Link your account: sign in with your passkey, open **Settings → Sign-in** and click **Link account**. On a fresh install, open the `invite` link and choose the single sign-on button instead of creating a passkey.
4. Optionally set `DRIFTWATCH_PASSKEY_LOGIN=false` so the login page only offers single sign-on. It only takes effect while an identity of the configured issuer is linked (or right away with auto-register on, see below), and `driftwatch invite` still works as a way back in.

By default only linked accounts can sign in: having an account at the provider is not enough.

**Letting the provider decide (auto-register).** Driftwatch has one shared account. With `DRIFTWATCH_OIDC_AUTO_REGISTER=true`, anyone who completes sign-in at the provider is linked to it on their first sign-in, with no invite or passkey needed, and shows up under *Settings → Sign-in*. That makes the provider's access settings the real gate: in Pocket ID, for example, restrict the client to an allowed user group. To have Driftwatch check as well, set `DRIFTWATCH_OIDC_ALLOWED_GROUPS` (e.g. `driftwatch-admins`). Driftwatch then requests the `groups` scope and refuses any sign-in, including by already linked accounts, whose ID token has none of those groups in its `groups` claim. Unlinking an account in *Settings → Sign-in* ends its sessions, but while auto-register is on it doesn't block that account: it is linked again the next time it signs in. Remove the person's access in the provider (or their group) to keep them out. Your existing passkeys, sessions, agents and CA are kept when you upgrade; the new tables are added on start.

### 3. Agents

In the UI go to **Settings → Agents → Add agent**. You get a `compose.yaml` and a `.env` (or a single inlined file) containing a fresh certificate for that machine. Copy them to the server, add your `TS_AUTHKEY`, and run `docker compose up -d`. The machine turns green within a few seconds.

## Configuration

All settings are environment variables (each also has a `--flag`; see `driftwatch --help`).

| Variable | Mode | Default | Description |
| --- | --- | --- | --- |
| `DRIFTWATCH_MODE` | both | `agent` | `agent`, `control`, or `docker-jobs` (see [Jobs](#jobs)) |
| `DRIFTWATCH_LISTEN` | agent | `0.0.0.0:7443` | mTLS listen address |
| `DRIFTWATCH_CA`, `DRIFTWATCH_CERT`, `DRIFTWATCH_KEY` | agent | – | PEM or base64 of PEM, issued by the control server |
| `DRIFTWATCH_KEY_FILE` | agent | – | File with the private key, instead of `DRIFTWATCH_KEY`: keeps it out of `docker inspect` |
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
| `DRIFTWATCH_USAGE_HISTORY_DAYS` | control | `7` | Days of each machine's CPU, memory and network history to keep (0 to 365). `0` turns the history off, and with it the once-a-minute sample |
| `DRIFTWATCH_SWITCHBOARD_URL` | control | – | Switchboard's address for notifications, e.g. `http://switchboard:8080`: `https://`, or `http://` to loopback or a container on the same Docker network. The source token is set in *Settings → Notifications*. https trusts the public roots plus `DRIFTWATCH_OIDC_CA_FILE`. Unset: no notifications |
| `DRIFTWATCH_OIDC_ISSUER` | control | – | OpenID Connect issuer URL (`https`). Single sign-on is off unless this is set. Endpoints come from `<issuer>/.well-known/openid-configuration` |
| `DRIFTWATCH_OIDC_CLIENT_ID` | control | – | Client ID registered with the provider (required with an issuer) |
| `DRIFTWATCH_OIDC_CLIENT_SECRET` | control | – | Client secret (required with an issuer) |
| `DRIFTWATCH_OIDC_CLIENT_SECRET_FILE` | control | – | File with the client secret, instead of `DRIFTWATCH_OIDC_CLIENT_SECRET` |
| `DRIFTWATCH_OIDC_SCOPES` | control | `openid profile email` | Scopes to request (space-separated); `openid` is always added |
| `DRIFTWATCH_OIDC_CA_FILE` | control | – | PEM file of extra CA certificates to trust for the issuer, in addition to the built-in public roots |
| `DRIFTWATCH_OIDC_BUTTON_LABEL` | control | `Sign in with SSO` | Label of the single sign-on button, e.g. `Sign in with Pocket ID` |
| `DRIFTWATCH_OIDC_AUTO_REGISTER` | control | `false` | `true` links an identity that isn't linked yet on its first sign-in and signs it in, so anyone the provider lets through gets in. Restrict access in the provider |
| `DRIFTWATCH_OIDC_ALLOWED_GROUPS` | control | – | Comma-separated group names. When set, every single sign-on (and auto-linking) needs at least one of them in the ID token's `groups` claim, and the `groups` scope is requested |
| `DRIFTWATCH_PASSKEY_LOGIN` | control | `true` | `false` hides passkey sign-in once a single sign-on identity is linked, or right away with auto-register on. Passkey registration through `invite` keeps working |
| `DRIFTWATCH_HOST_STATE` | both | – | Directory with the host collector's files, mounted read-only (see [Host alerts](#host-alerts)). On the control server it is for the local machine. Unset: no host alerts for that machine |
| `DRIFTWATCH_JOBS_DOCKER` | agent, docker-jobs | – | The Unix socket between `docker-jobs`, which creates it, and the agent. Unset: the agent can't run [jobs](#jobs) |
| `DRIFTWATCH_JOBS_ADDRESS` | agent, docker-jobs | – | The agent's fixed IPv4 address on its own Docker network. Required with `DRIFTWATCH_JOBS_DOCKER` |
| `DRIFTWATCH_JOBS_PORTS` | agent, docker-jobs | `20490-20505` | Ports at that address for the jobs' files. They aren't published |
| `DRIFTWATCH_LOG` | both | `info` | Log filter, e.g. `debug` |

Short agent addresses such as `driftwatch-nas` are expanded with your tailnet domain, which is taken from `DRIFTWATCH_PUBLIC_URL` when that is a `*.ts.net` name. Behind nginx, set `DRIFTWATCH_TAILNET` (e.g. `tail1234.ts.net`) for that, or enter the agent's full `*.ts.net` name or its `100.x.y.z` address.

## Usage

The overview lists what needs attention (machines that are offline, containers that are unhealthy, restarting or dead) and shows each machine's CPU, memory, disk, network and uptime. Click a machine for a sortable table of its containers, and open a container or compose project to see its usage above the logs.

- Live usage is collected only while the UI is open, every 5 seconds, and reaches the browser over server-sent events (`/api/machines/events`). Closing or hiding the tab stops it.
- **History**: the control server also samples each machine's own CPU, memory and network once a minute, whether the UI is open or not, and keeps it in its database for `DRIFTWATCH_USAGE_HISTORY_DAYS` (7 by default). This sample reads only the host's counters, not Docker. The machine page graphs the last hour, day or week; longer ranges are averaged, and CPU also shows the peak of each stretch. A machine that was unreachable leaves a gap. Container usage has no history.
- **Host network** needs two read-only mounts in the container, which the generated compose files have: `/sys/class/net:/host/sys/class/net:ro` and `/sys/devices:/host/sys/devices:ro`. They show the host's devices (hardware, MAC addresses, counters), not its processes or files. Only network cards are counted, so container traffic isn't counted twice. Everything else about the host works without a mount.
- **Host disk** is the file system Docker stores its data on. Other disks aren't shown.
- **Container CPU** is like `docker stats`: 100% is one core. **Memory** leaves out the page cache that can be dropped, and shows the limit if there is one.
- **Container disk** is what the container wrote to its own file system, refreshed every 5 minutes. Volumes and bind mounts aren't included.
- Containers that share a network (`network_mode: service:…`) report the same traffic. Containers on the host's network, or with none, have no numbers of their own.
- An agent from before this feature keeps working for logs, and the UI says it needs an update.

## Notifications

Set `DRIFTWATCH_SWITCHBOARD_URL` on the control server, then in [Switchboard](https://github.com/Moudoux/switchboard) add a source for Driftwatch, make a token, and paste it under *Settings → Notifications*. Driftwatch sends a hello and keeps the token only if Switchboard takes it. Settings and rules are shared by everyone who signs in.

Each rule has a name, a priority (Switchboard's 1–5), the machines it covers (all, including ones added later, or a list), and for container, update and log rules the containers it covers (all, or name patterns such as `cashpulse`, `ferrofluid*` or `*-db`, matched whole). These are the kinds (and four more for [host alerts](#host-alerts)):

| Rule | Fires when | Options |
| --- | --- | --- |
| **Machine offline** | the control server can't reach a machine (or its Docker) for the wait | the wait, so a blip says nothing; also when it is back |
| **Container** | a container stops, restarts, or its health check fails | only failures (exit codes other than 0 and 143, the codes of a clean `docker stop`; 137 counts, as the out-of-memory killer uses it); also when it has run well for a minute again |
| **Container updated** | a container is recreated with another image, such as by a deploy | – |
| **Log line** | a line contains a text, or matches a regular expression | match case; exceptions (lines that also contain a text, or match a regex, each with its own match case, are skipped); stdout, stderr or both; a quiet time after each notification, during which further matches in that container are counted and then sent as one; quiet during upgrades; whether the line goes in the notification |

- Machines and containers are checked at every status poll (`DRIFTWATCH_POLL_INTERVAL`), whether the UI is open or not. Containers are compared by name, so a container rule says nothing of a compose-recreated container (a new id), and tells about each container once until it is well again.
- **A reboot is one notification**, not one for every container: when a machine has booted since the last poll, a container rule says that it was restarted, and nothing if *Machine offline* has told you already. A container that fails again after the boot, or isn't back about 2 minutes later, is told on its own.
- **Container updated** compares the digest the image is pinned to (`app:latest@sha256:…`), or else the image's id, so a moved `latest` counts, while a restart or recreating from the same image doesn't. The notification shows the image and digest, and the version and commit if the image has the `org.opencontainers.image.version` and `.revision` labels. The last image seen is stored, so updates made while the control server was down, such as its own, are told about once it is back. The first time a container is seen says nothing. Agents from before this rule don't send image ids or labels: until they are updated, only a changed image reference (a tag or a pinned digest) counts there.
- For log rules the control server follows the logs of the running containers they cover, one stream per machine, and only while notifications are on and a token is set. It resumes from the last line after a restart of the stream.
- **Quiet during upgrades** (on unless you turn it off, also for rules made before it existed) holds each match for about 90 seconds. If another container on the machine was replaced by a new one of the same name around the time of the line (from 30 seconds before it was created to 90 seconds after), the match is left out: a proxy that can't reach an app during its upgrade says nothing. Errors that go on longer are sent, and so are those of the replaced container itself. Matches still held when the control server stops are lost.
- Notifications link to the machine or container's page (a switch in the settings), carry the tags `driftwatch` and the event (`machine-offline`, `machine-restarted`, `container-stopped`, `container-updated`, `log-match`, …) and `data.kind`, `data.machine`, `data.container` and `data.rule`, for routing in Switchboard. The latest 500 are listed with whether Switchboard took them.
- A notification that waits when the control server stops is sent after the restart, unless it is more than an hour old: then it is listed as failed (`restarted`). After a crash one may come twice.

## Host alerts

Driftwatch can tell you about the servers themselves: a login it doesn't know, updates that wait, a restart that is needed, a service that failed. A collector on the server writes this to a directory, which is mounted read-only into the agent (or, for the local machine, the control server). Driftwatch doesn't include a collector; [docs/HOST-ALERTS.md](docs/HOST-ALERTS.md) describes the files and what one must do.

```yaml
    environment:
      DRIFTWATCH_HOST_STATE: /host/hostwatch
    volumes:
      # The directory, not the file: the collector replaces the file.
      - /var/lib/hostwatch:/host/hostwatch:ro
```

| Rule | Fires when | Options |
| --- | --- | --- |
| **Unknown login** | an SSH login isn't approved, or anyone logs in on the console | a quiet time per user, key and address, during which more of the same are counted and then sent as one; whether the address and key go in the notification |
| **Host unwatched** | the collector stands still for 2 minutes while the machine is online, its data is gone or unreadable, or its login history was reset or has a gap | – |
| **Failed logins** | logins fail | a quiet time and whether names and addresses go in the notification, as above. An alert says when the attempts were and lists only those not told yet |
| **Host needs attention** | a restart is needed, updates wait, a service failed, or the package lists are more than 3 days old | which of these |

- **Approving**: *Settings → Server logins* and the machine's page list each login seen, once per user, key and address. Approve one for its address or for a range; user, key and address must all match, on that machine. Nothing is approved by itself, and password and console logins can't be.
- **Nothing is lost**: these alerts are stored with the read position and sent until Switchboard takes them, over an outage of Switchboard and a restart of the control server. After a crash one may come twice, with the same `data.alertId`. With notifications (or the rule) off, logins are still listed, but not sent later.
- What needs attention is said once: an update once per version, a service until it has been well for 10 minutes.
- Notifications carry the tag `security` (logins, unwatched) or `maintenance` (attention), for routing in Switchboard.

## Power control

A machine that something else can switch on, such as a home server with a network power button, can be turned on and off from its page. Set it up under *Settings → Agents → ⋯ → Power control*; Driftwatch logs in to the device once, without pressing anything, before it saves.

| Controlled by | Needs | How it works |
| --- | --- | --- |
| **Network power button** | an ESP8266 or similar wired to the motherboard's power pins: `GET /`, `POST /press` (a short press) and `POST /force-off` (a long one), over http with an HTTP digest login (MD5) | *Turn on* and *Shut down* press shortly, *Force off* holds the button |

- **Only the control server** talks to the device, so it must be able to reach it. From a container, use an IP address: names in `.local` usually don't resolve there.
- **Whether the machine is on** is asked of its agent right before each press, since a press does the opposite on a machine that is in the other state. *Turn on* is refused while the machine answers at all, and *Shut down* while it doesn't.
- **A machine you turned off isn't offline**: it shows as off, and *Machine offline* rules say nothing until it has been turned on and stays away for 10 minutes. This survives a restart of the control server. *Container* rules don't mention its containers stopping and starting with it either; one that keeps crashing or turns unhealthy once the machine is back still counts.
- *Shut down* only asks. What a press does is up to the operating system (on Linux, `HandlePowerKey` in `logind.conf`, `poweroff` by default).

## Jobs

A small machine that is always on, and a stronger one: hand a container to the stronger one, and it works on **your** files, over the network, as if they were local.

```sh
dw run --on desktop -v ./videos:/data ghcr.io/example/worker process /data
```

- Reads and writes go to your folder as they happen. Nothing is copied over and back, and new files belong to you.
- The output goes to your terminal, and `dw` ends with the container's exit code, once every write has arrived. Ctrl-C cancels the job and removes everything of it.
- One job at a time runs on a machine, the oldest first. A machine with [power control](#power-control) can be [turned on for jobs](#turning-the-machine-on-and-off) and turned off again after them.
- Files go over the LAN only, never over Tailscale, and they are encrypted on the way. Through a Raspberry Pi 4 as the control machine, that is 40 to 60 MB/s. It suits jobs that compute a lot for each byte, and less so ones that open many small files.
- It runs with your uid and gid, so it can use the same files as you. An image that needs its own user can [have it](#which-user-a-job-runs-as).
- Images can be public, already on the machine, or private with a [login](#private-images) that the key may use.

How it works, and what happens when a part of it fails: [docs/JOBS.md](docs/JOBS.md).

### Setting up a machine for jobs

It needs Linux with rootful Docker, and the control server behind an HTTPS reverse proxy on the same LAN.

1. **The proxy** has to pass on upgraded connections, as for WebSockets. [deploy/control/nginx.conf](deploy/control/nginx.conf) does, and has the two buffer settings that make files faster.
2. **The jobs' network and its firewall rules**, on the machine, from [deploy/worker](deploy/worker). Jobs reach the internet, but no private address and not the machine itself. Driftwatch can't check the rules, so don't skip them.

   ```sh
   sudo install -D -m 644 driftwatch-jobs.nft /etc/nftables.d/driftwatch-jobs.nft
   sudo install -m 644 driftwatch-jobs-firewall.service /etc/systemd/system/
   sudo systemctl daemon-reload && sudo systemctl enable --now driftwatch-jobs-firewall
   docker network create -o com.docker.network.bridge.name=driftwatch-jobs \
     -o com.docker.network.bridge.enable_icc=false driftwatch-jobs
   ```

3. **The agent**: replace its `compose.yaml` with [deploy/worker/compose.yaml](deploy/worker/compose.yaml), put `serve/` next to it, keep the `.env`, and run `docker compose up -d`. It adds `docker-jobs`, and gives the agent a Docker network of its own with a fixed address, which Tailscale passes port 7443 on to.
4. **In the web UI**: *Settings → Agents → ⋯ → Jobs*. It says what is missing, if anything. [*Test*](#testing-a-machine) shows whether its files get there, and how fast. Turn on *Accept jobs*, and set [limits](#limits) if a job shouldn't get the whole machine. *Settings → Job keys* shows the address that files go through; set it there if Driftwatch doesn't find it.

Going back to an agent without jobs: Tailscale remembers the port it passes on. After starting the old `compose.yaml`, run `docker compose exec driftwatch-tailscale tailscale serve reset`, then `docker compose restart`.

### Testing a machine

*Settings → Agents → ⋯ → Jobs → Test* mounts a few files from Driftwatch on the machine for a few seconds. It shows the LAN address, the response time, how fast one large file is read and written, and how many small ones each second. If something doesn't work, it says which part: the LAN address, the mount, or reading and writing.

- It works before the machine accepts jobs. It never turns a machine on, and is refused while a job waits or runs there. Jobs that come meanwhile wait.
- A job's files can be slower, since they first have to get from your program to Driftwatch.
- Its files are in the control server's own memory: about 40 MB for a few seconds, and nothing on its disk.
- An agent or `docker-jobs` from before this button has to be updated first.

### A key, and the first job

1. *Settings → Job keys → New key*: a name, the machines, when it expires, and its [limits](#limits). It is shown once. It has the address and the CA in it, so it is all that a client needs.
2. `dw` is in the [releases](https://github.com/Moudoux/driftwatch/releases) for Linux on amd64 and arm64, or `cargo build --release -p driftwatch-cli`.
3. `dw login` asks for the key, and stores it for your user. A program or container takes it from `DRIFTWATCH_JOB_KEY_FILE` or `DRIFTWATCH_JOB_KEY` instead. Never put it on a command line.
4. Check the firewall with the first job, with an address on your LAN that answers, such as the router's:

   ```sh
   dw run --on desktop alpine:3 sh -c 'nc -z -w 3 192.168.1.1 80 && echo REACHED || echo refused'   # has to be: refused
   dw run --on desktop -v ./:/data alpine:3 sh -c 'id -u; ls -l /data'
   ```

`dw run --help` has the options: read-only folders (`:ro`), `--scratch` for temporary files on the machine's own disk, `-e`, `--network none`, `--cpus`, `--memory`, `--timeout` (24 hours unless set, or the [limit](#limits)), `--user image`. What the exit codes mean is in [docs/JOBS.md](docs/JOBS.md#the-command-line).

#### Which user a job runs as

- **Your own uid and gid**, whatever the image says. If you are root, it is root in the container.
- **The image's own user with `--user image`**, or root if it names none. That is for programs that only work as that user. They can use the same files: these look like their own, and new ones belong to you.
- **Images that start as root and then switch to another user don't work with `--user image`**, such as those of many databases and web servers. Jobs have no capabilities, and switching needs one. Try them without it: many don't switch if they aren't started as root.
- For the same reason, root in a job can't change the owner of files, or open files of the image that belong to others and are closed to it. Installing packages often needs that.
- If Docker on the machine shifts ids (`userns-remap`), containers only have the ids 0 to 65535. A job with a higher one is refused.

#### Limits

A machine and a key can each have limits for the CPUs, memory and run time of a job, and the lower one counts. A job that asks for more is refused. One that asks for nothing gets all CPUs, 80% of the machine's memory and 24 hours, or the limit if that is lower. A key can have 20 jobs that wait or run, unless you change that; all keys together 200. Jobs that wait keep what they asked for when a limit changes.

#### Private images

*Settings → Job keys → Registry logins* stores logins, each for a registry and a path, such as `ghcr.io/example`, or `docker.io/example` for Docker Hub. Then tick the login in each key that may use it. No key has one by itself.

- **Use a token that can only read packages**, such as a classic GitHub token with just `read:packages`. Logins are stored as plain text in Driftwatch's database, and the machine sees one while it pulls an image.
- **A key without the login can't use any image below its path**, also not a public one, and not one that is on the machine already. If two logins fit an image, only the one with the longer path counts. What an image is called decides: one that you tag by hand under another name isn't covered.
- **To change a token, replace the login** instead of deleting it: its keys keep it. Once a login is deleted, every key can run those of its images that are still on its machines.
- A job that waits needs the login when it starts. If its key has lost it by then, the job fails.
- A login is stored without trying it. If the registry doesn't take it, the job fails and says so, or uses the image that is on the machine and says that.
- Both the agent and `docker-jobs` have to be new enough. Otherwise the job fails and says so, and the login isn't sent.

#### Turning the machine on and off

With [power control](#power-control), *Settings → Agents → ⋯ → Jobs* has the switch *Turn on for jobs*. It is off at first. A job that waits then turns the machine on, and the *Jobs* page and `dw` say so.

- **At once if you turned it off in Driftwatch.** Otherwise only after it hasn't answered for 10 minutes, since a power button does the same for on and off. **A machine that is on but can't be reached for that long is shut down by this**, such as when Tailscale is down. Leave the switch off if that would be bad.
- **Once for each job.** If the machine isn't there after 10 minutes, the job fails, and no other job tries until the machine was online or you turn it on in the web UI.

*Turn off afterwards* is a second switch, also off at first. The machine is shut down 10 minutes after its last job. It stays on if

- **no job turned it on**, or you have used its power button in Driftwatch since. Then it is yours.
- **somebody has logged in since**, over SSH or on the console. Driftwatch knows that only with [host alerts](#host-alerts) set up for the machine, and the switch says so if they aren't. With them, it also stays on while their data can't be read.
- **it didn't shut down the first time.** It is never asked twice, since a second press could turn it on again.

The *Jobs* page and the machine's own page say when it is turned off, or why it stays on. A job that comes while it shuts down turns it on again.

#### Good to know

- **Revoking a key ends its jobs.** One that expires only can't submit new ones.
- **The *Jobs* page in the web UI** has what waits and why, what runs, and what ended in the last 30 days, each with its settings and its log. Jobs can be cancelled there. It doesn't show their commands, which could have secrets in them.
- **Job containers don't show up** anywhere else: not among a machine's containers, in notifications or in MCP.
- **The end of a job's output is kept** on the control server: the last 1 MiB, for 30 days, and 100 MiB for all jobs together. Everybody who is signed in to the web UI may read it, so a job shouldn't print secrets.
- **While a job can't reach its files**, because the control server or the submitter is away, other programs on that machine write to disk slowly. It ends when the files are back, or after 2 minutes without the submitter.
- **After an upgrade of Docker**, `docker-jobs` starts again by itself, since its socket is replaced, and running jobs go on. An agent or socket proxy that mounts `docker.sock` has to be restarted by hand.
- **Rust programs can submit jobs by themselves**, with the library in `crates/driftwatch-client`. They can also give a job files that are only in their memory, or that they decrypt while the job reads them. How to add that to an app: [docs/JOBS-INTEGRATION.md](docs/JOBS-INTEGRATION.md).
- **Don't submit from the machine that runs the job.** The two can end up waiting for each other.

## MCP for AI agents

*Settings → MCP access* makes keys for the endpoint `https://<your public URL>/mcp` (MCP's Streamable HTTP, stateless). The key is shown once, with the command for Claude Code:

```sh
claude mcp add --transport http driftwatch https://logs.example.lan/mcp \
  --header "Authorization: Bearer dwmcp_…"
```

| Tool | Needs | What it does |
| --- | --- | --- |
| `list_machines` | – | Machines in scope: reachable or not (with the error), last seen, OS, CPUs, memory, Docker version, containers running |
| `list_containers` | – | Containers in scope: image, state, Docker's status (uptime, exit code, health), compose project and service |
| `get_logs` | logs | The newest lines of a container, optionally in a time range or one stream |
| `search_logs` | logs | Text or regex search over up to 20 containers of a machine in a time range (default the last hour), newest matches first; filtering runs on the machine |
| `get_usage` | usage | CPU, memory, disk and network of a machine and its containers, measured over a second |
| `list_notifications` | notifications | The notification rules and the latest notifications, without host alerts |

Times are RFC 3339, Unix seconds or relative (`15m`, `2h`, `1d`). Reading a range of logs needs agents from this release (`/v1/logs/range`); older agents keep working for everything else, and the tools say so.

## Using the log viewer

- Click a container, or a compose project to merge all of its containers into one stream. Chips at the top show or hide individual containers.
- Press `/` to filter lines (matches are highlighted) and `Ctrl K` to filter the sidebar.
- Use the stdout/stderr toggle, timestamps, line wrap, pause, download and history size controls in the toolbar.
- Stopped and restarted containers show inline markers, and the stream resumes automatically. If an agent drops off, the stream reconnects and continues from the last line, without duplicates.
- ANSI colours are rendered. The newest 50,000 lines are kept in the browser.

## Development

Requirements: Rust 1.101 (`rust-toolchain.toml` pins 1.101.0; rustup installs it), a C compiler (AWS-LC and SQLite are built from source), Node 26 and pnpm.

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
  filter.rs        log line patterns and container name globs
  docker.rs        read-only Docker API client and log decoder
  hostwatch.rs     the host collector's files: reading, limits, cleaning
  host.rs          the machine's own CPU, memory, disk, network, boot time
  pki.rs           CA and certificate issuing, rustls configs
  jobs/            running jobs: the agent's NFS ports, docker-jobs, the keeper
  control/
    mod.rs         control startup and state
    api.rs         JSON + SSE API
    auth.rs        sessions, invites, passkey ceremonies
    oidc.rs        OpenID Connect sign-in flow and identity linking
    oidc/client.rs discovery, JWKS, code exchange, ID token checks
    outbound.rs    HTTPS client for the issuer and Switchboard
    notify/        Switchboard notifications: rules, the engine, the sender, host alerts and their outbox, /api/notifications
    hosts.rs       /api/machines/{id}/host and /api/host-logins
    jobs/          jobs: keys, queue, the streams between submitter and agent
    mcp/           the MCP server at /mcp, keys and their permissions, the tools
    webauthn.rs    passkey ceremonies on webauthn-rs (ES256 / ES384 / RS256)
    machines.rs    agent client, polling, resilient log streams
    usage.rs       rates from two usage samples
    history.rs     once-a-minute usage history of each machine, /api/machines/{id}/history
    db.rs          SQLite
    snippets.rs    generated compose files
web/               React + Vite + Tailwind UI (embedded into the binary)
crates/            jobs: the messages, the NFS server, the client library and the command dw
deploy/            example files: agent, control server, and worker for a machine that runs jobs
```

## CI

- **CI** (`.github/workflows/ci.yml`): UI typecheck and build, `cargo fmt`, `clippy -D warnings`, tests, and `cargo audit -D warnings` (`scripts/audit.sh`). Runs on pull requests, and as the first step of the workflow below.
- **Build & publish** (`.github/workflows/release.yml`): once the tests pass, multi-arch image to GHCR on every push to `main` (`latest`, `sha-…`) and on `v*` tags (semver tags). Tags also create a GitHub release with `driftwatch-linux-amd64` / `-arm64` and `dw-linux-amd64` / `-arm64` binaries. The Rust code is cross-compiled on the runner, so the arm64 build needs no emulation. A push to `main` then triggers the deploy to my own control server; agents are updated by hand.

## License

[MIT](LICENSE)
