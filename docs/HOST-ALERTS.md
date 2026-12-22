# Host alerts: logins, updates and health of the servers

Status (2026-12-22): Driftwatch's part of phase 1 is built (README.md, "Host alerts"). The collector, the mounts and
the deployment in system-config are next, then the rollout and phase 2.

## Goal

Driftwatch tells me through Switchboard when one of my servers needs attention: an SSH login it doesn't know,
updates that are waiting, a restart that is needed, a failed service. The servers are the Pi (`local`, the
control server), two cloud servers (agents).

## Decisions

- **Driftwatch carries it.** The control server already reaches every agent, so there are no new routes, no
  change to the Tailscale policy, and no Switchboard token on the Oracle servers.
- **The agent gets no new power over the host.** No journal, no `docker.sock`, no host namespaces. It reads one
  JSON file from a read-only mount.
- **A small collector on each host writes that file.** It belongs to system-config, not this repo. This repo
  defines the file (below).
- **Judgement is on the control server**: which logins are known, what was already said, and the read position.
  A compromised server can't approve its own login.
- **Known logins are silent.** Every taskpod run is an SSH login.

Rejected: mounting the journal in the agent (all of the host's logs, in a container on the network), sending from
each server to Switchboard (new routes and tokens), and a container that prints events for the existing log rules
(those keep their position in memory only, and can't express state such as "an update is waiting").

## What it can't do

- Someone with root on a server can stop the collector or fake its file. It catches the way in and clumsy
  tampering, not a careful attacker who already has root.
- A break-in through a container or a CI job makes no SSH login. That is for phase 2.
- If the Pi is down, nothing is sent. That needs an outside service that notices the Pi's silence: separate work.

## The files (version 1)

The collector writes two files to `/var/lib/hostwatch` on the host. The directory is mounted read-only at
`/host/hostwatch`, and `DRIFTWATCH_HOST_STATE=/host/hostwatch` points the agent (on the Pi: the control server) at it.
The reader is `src/hostwatch.rs`.

- Mount the directory, not a file: `state.json` is replaced with a rename, which a file mount doesn't follow.
- `/var/lib` and not `/run`: a systemd `RuntimeDirectory` is made again on a restart, which leaves the container
  with the old one. This also keeps the sequence across restarts.

### `beat`

A plain decimal number that goes up about every 10 seconds, also when nothing happened. Overwrite it in place (no
rename, no fsync): it is the only thing written all the time. It may start over, since only a change counts. When it
hasn't changed for 2 minutes while the machine is online, Driftwatch says that the host is no longer watched.

### `state.json`

Written only when something in it changed: to a temporary file in the same directory, fsync, rename.

```json
{
  "version": 1,
  "log": "5f0c6c0e-0d0a-4b55-9a53-3c1f6c7f2a11",
  "writtenAt": 1787306400,
  "lastSeq": 19,
  "events": [
    {"seq": 18, "at": 1787306300, "type": "login", "user": "ubuntu",
     "source": "100.64.0.1", "method": "publickey", "key": "SHA256:…"},
    {"seq": 19, "at": 1787306390, "type": "console_login", "user": "ubuntu", "tty": "ttyS0"}
  ],
  "failedLogins": {
    "total": 4211,
    "recent": [{"at": 1787306350, "user": "root", "source": "203.0.113.9"}]
  },
  "status": {
    "restartNeeded": {"since": 1787300000, "packages": ["linux-image-…"]},
    "updates": [{"group": "docker", "package": "docker-ce", "installed": "…", "available": "…"}],
    "listsUpdatedAt": 1787290000,
    "failedUnits": ["foo.service"]
  },
  "cursor": "the collector's own; Driftwatch ignores it"
}
```

| Field | Meaning |
|---|---|
| `log` | Random, made with the state, 1 to 64 of `A-Za-z0-9_-`. A new one means the history was reset, which alerts. |
| `lastSeq` | The last `seq` given out, 0 before the first. Never goes down within one `log`. |
| `events` | The latest logins, oldest first, `seq` strictly rising. At most 500: drop the oldest. If one is dropped before Driftwatch read it, that alerts. |
| `login` | `source` is the bare address. `method` and `key` as sshd logs them (`publickey`, `SHA256:…`). Leave out what isn't known: such a login can't match an approval, so it alerts. |
| `failedLogins` | Not in `events`, so a flood of attempts can't push a login out. `total` only goes up within one `log`; `recent` holds the last 20, newest last. |
| `status` | A field that is missing or `null` means "couldn't tell" and changes nothing. None is `[]`, and `false` for `restartNeeded`. |
| `updates` | Those worth telling: told once per `group`, `package` and `available`. |

- Times are Unix seconds. The file may be 512 KiB, updates, packages and units 100 each, a string 256 characters.
  A file that breaks the format is refused whole and alerts after 2 minutes; long lists and strings are cut.
- Unknown fields and event types are ignored, so the collector can be newer.
- Control and text direction characters are replaced with U+FFFD, not dropped.
- Test a file without a server: put it in a directory with a `beat` and point a control server's
  `DRIFTWATCH_HOST_STATE` there (CLAUDE.md, "Testing end to end locally").

## Driftwatch (phase 1, this repo): built

- `GET /v1/host?log=…&after=…` answers `ok`, `notSetUp`, `missing` or `invalid`, with only the events after that
  position. The control server takes a 404 as an older agent.
- An unapproved login alerts every time, with a quiet time (an hour by default) per user, key and address in which
  repeats are counted and then sent as one.
- The first look at a file handles all of its events: expect one alert that lists the logins it holds.
- What needs attention is said once, until it has been well for 10 minutes: a service that a timer starts looks well
  each time it runs, just before it fails again.
- Alerts wait in SQLite until Switchboard takes them, at most 200 per machine; more are counted on the newest.

## Collector (phase 1, system-config, after Driftwatch's part)

What it must do beyond the format above:

- **Save the journal cursor in `state.json`** (`cursor`), so events and position are stored together. A cursor kept
  elsewhere can be ahead of the events after a crash, and a login is lost.
- **On the first start** begin at the journal's end, or a short way back. On a cursor that the journal no longer has,
  make a new `log`, so the gap is told.
- **Gather for a moment before writing** (the 10 s of the beat will do): under a flood of failed logins `state.json`
  shouldn't be written once per attempt.
- **Raise `beat` only when the journal is really being read.** A beat from a thread of its own hides a reader that hangs.
- **Check `status` every few minutes**, not at every beat, and write only if it changed.

One script and one systemd service for all three servers, in `debian.task`. Python's standard library only.

- **User:** a system user of its own, in the group `systemd-journal`, with no network access (`PrivateNetwork=`,
  `RestrictAddressFamilies=AF_UNIX`) and the usual systemd hardening. `StateDirectory=hostwatch`.
- **Readable only by the container's user:** the group is the one the container runs as, directory 750 and file
  640. Other users on the server, such as one for CI jobs, must not be able to read it.
- **Logins** come from the journal as JSON, with a saved cursor. Any local user can write a message that says
  `sshd`, so match on fields journald sets itself (`_UID=0`, `_SYSTEMD_UNIT`, `_COMM` or `_EXE`), not on
  `SYSLOG_IDENTIFIER`. The Pi's OpenSSH is 10.0 and Ubuntu 24.04's is 9.6. Since 9.8 sessions are logged by
  `sshd-session` instead of `sshd`. Read the message formats in the source of both versions, and parse lines with
  a user name in them so that a hostile name can't pass for another field.
- **Updates:** Docker's packages as one group on all three. The kernel only when an update has waited 3 days, since
  it installs by itself: from `noble-security` on Oracle, and with `kernel-update.timer` on the Pi. Compare installed with
  candidate versions from the lists `apt-daily.timer` already refreshes; the collector never runs `apt update`.
- **Restart needed:** `/run/reboot-required` and `/run/reboot-required.pkgs`.
- **Failed units:** `systemctl --failed`, which includes `apt-daily-upgrade.service` and `kernel-update.service`.
- The smallest server has 1 GiB of memory: set a memory limit and measure it.

Compose changes: the mount on both agents and on the Pi's control server. The collector's task comes before
`driftwatch` (`needs`), or Docker makes the missing directory itself, as root.

## Rollout

1. Driftwatch is released. Nothing changes until the file is mounted.
2. New digest in `pi/versions.yaml` and `oracle/versions.yaml`, the collector and the mounts, then an apply per server.
3. Turn on the rules, log in from each device and approve it.
4. Test for real on each server: a login from an unapproved key or address, a failed login, the collector stopped,
   Switchboard stopped during a login, and the control server restarted during a login.

## Phase 2, after phase 1 has run for a while

These need some root access on the host, so each is a separate decision:

- a changed `authorized_keys`, a new user, a change to the sudo or docker group
- new listening ports, new systemd units and timers, new cron entries
- decoy credential files that alert when read (auditd)
- containers that aren't in the task files, or that are privileged or mount the Docker socket
