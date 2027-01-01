# Jobs: run a container on another machine, with the submitter's own files

Status (2027-01-01): **phases 1 and 2 are built**, and everything below describes them unless it says that it comes later ("Build
order"). The README has the guide for setting it up. Everything was tested in virtual machines, and the main parts also on real machines: see "Prototype
results" and the sections after it. Of phase 3, two corrections ("A restart during a mount"), logins for private registries, and files in memory or encrypted ones are built. Only files over Tailscale are left, and they wait until they are needed.

Claims are marked where it matters: **[source]** was read in the source of the version named, **[measured]** was
measured, **[verify]** is an assumption that still has to be proved.

## Goal

A small always-on machine runs the control server and the apps. A stronger one is usually off. A program on the
small machine, or a person at their computer, hands a container to the stronger machine:

```sh
dw run --on desktop -v ./videos:/data ghcr.io/example/worker process /data
```

Driftwatch turns the machine on if needed, runs the container there with that machine's CPU and memory, and turns it
off again. The container works on the submitter's files **live, over the network**, as if they were local.

## Requirements

1. **The submitter owns the files.** Whoever submits a job (a container, a person, the control server's host) serves
   the job's files itself, with its own permissions. There is no central list of paths and no file daemon, and
   Driftwatch gets no access to anyone's files.
2. **Files behave as if the submitter changed them.** The job runs with the submitter's uid and gid by default, and with the image's own user if
   it is asked to.
3. **Live.** Reads and writes go to the submitter's files as they happen. There is no mode that copies a folder over
   and back.
4. **An API key is all the setup.** Made in the web UI, given to the CLI or library, and it works. The one exception is
   a one-time change on each machine that runs jobs ("Setting up a worker").
5. **File data uses the LAN** when both machines are on it, never silently the tailnet.
6. **A Rust library is the core**, so apps can integrate it. The CLI is a thin wrapper around it.
7. **Settings are in the web UI**: which machines accept jobs, LAN or Tailscale, limits, keys.

Not goals: a cluster scheduler, services that keep running, building images, live databases on a mount.

## Overview

```text
 submitter (library)            control machine                       worker machine
┌───────────────────┐   ┌───────────────────────────┐   ┌──────────────────────────────────┐
│ app or `dw run`   │   │  nginx ──► Driftwatch     │   │  agent ──► docker-jobs ► Docker  │
│ NFS server for    ├──►│    ▲        (splices      │   │    │ NFS port        │           │
│ the job's folders │   │    │         bytes)       │   │    ▼                 ▼           │
└───────────────────┘   │    └──────────────────────┼───┤  kernel NFS mount ► job container│
                        └───────────────────────────┘   └──────────────────────────────────┘
            files: job → worker's kernel → agent → nginx → Driftwatch → nginx → library → disk
            control: Driftwatch → agent, over the existing mutual TLS link
```

- The **library** contains a user space NFSv3 server for the folders of one job. It opens files as its own process.
- **Driftwatch** authenticates both sides, keeps the queue and connects ("splices") byte streams. It doesn't parse
  NFS and stores no file data.
- The **agent** offers the NFS server on a port of its own, and has Docker mount it with the `local` volume driver.
- The **kernel** of the worker is the NFS client, so there is no FUSE and no privileged container.

### Why NFSv3

- Docker's `local` volume driver mounts `type=nfs` with the `mount` system call **[source: moby 29.10.2,
  `local_unix.go`]**, so the agent never mounts anything itself. The kernel takes `port` and `mountport`, so no
  portmapper is needed **[source: Linux 6.12, `fs/nfs/fs_context.c`]**.
- If a connection breaks, the kernel connects again and repeats its calls. The library has to make that safe ("Repeated
  calls").
- There are Rust servers. `nfs3_server` 0.12 (BSD-3) has COMMIT, zero-copy writes and a check of the caller's uid;
  `nfsserve` 0.11 has none of those and always answers `FILE_SYNC` **[source]**. Use a fork of `nfs3_server`,
  or changes upstream. It has to serve any byte stream (`process_socket` is private), answer repeated calls instead of dropping
  them, check permissions in `ACCESS` (it grants everything), report the real free space, tell `RMDIR` from `REMOVE`, and
  refuse hard links and FIFOs with `EPERM` **[source]**. The fork is `crates/driftwatch-nfs`, and its README lists every change.
- 9p can't recover from a lost connection. SMB's Linux semantics are weaker. FUSE needs privileges on the worker.

## A job, step by step

| State | What happens |
|---|---|
| `queued` | The submitter is attached and the job waits for its turn on the machine. |
| `startingMachine` | The machine is off and power control turns it on, by the rules under "Power". |
| `preparing` | The agent pulls the image, checks its architecture, and mounts the submitter's files. |
| `running` | The container runs. Logs go to the submitter and the web UI. |
| `finishing` | The container has ended; its last writes are on their way ("Finished means finished"). |
| `done` | Exit code and times. All writes have reached the submitter's files. |
| `failed`, `cancelled`, `lost` | With a reason a program can match on. `lost`: the submitter was away too long. |

A job may set how long it waits (`start_within`) and runs (`timeout`), so an app can fall back. The agent enforces
`timeout`, since the control server may be away.

## Connections

Everything a submitter or an agent opens towards Driftwatch is an ordinary HTTPS request to its public port that is
then **upgraded** to a raw byte stream (`Connection: Upgrade`, `Upgrade: driftwatch-job/1`), like a WebSocket but
without its framing and masking.

- A reverse proxy set up for WebSockets passes it on. After the `101`, nginx copies bytes both ways through one buffer
  per direction of `proxy_buffer_size`, one memory page by default **[source: nginx 1.31.11, `ngx_http_upstream.c`]**.
- When one side closes, nginx closes both. The protocol must not rely on half-closed connections **[source]**.
- `proxy_read_timeout` ends silent streams, so the control stream sends a ping every 15 s.
- It has to be HTTP/1.1: nginx has no upgrade over h2 or h3 (RFC 8441, RFC 9220) **[source]**. The client offers only
  `http/1.1` in ALPN. Two-way h2 through nginx would need `grpc_pass`, so a change to nginx's config.

### From the submitter

| Request | Purpose |
|---|---|
| `GET /api/v1/ca` | The CA certificate, without sign-in (see "Keys"). |
| `GET /api/v1/jobs/key` | What the key is good for: its name, machines and expiry. |
| `GET /api/v1/jobs/attach` (upgrade) | The job's control stream: one JSON message per line, both ways. |
| `GET /api/v1/jobs/{id}/data/{conn}` (upgrade) | One data stream: NFS bytes. |

`GET /api/v1/self/{nonce}` is only for Driftwatch itself: how it checks its LAN address ("LAN or Tailscale").

The first message on the control stream is `submit` (the job) or `resume` (its id and resume token). After that the
submitter gets `state`, `log`, `open` (please open data stream `conn`) and `exit`, and may send `cancel`. "Messages and
defaults" has the details.

### From the agent

- Control stays as it is: Driftwatch connects to the agent over mutual TLS. New routes: `GET /v1/jobs` (whether it can
  run jobs, and its running ones), `PUT /v1/jobs` (which jobs exist), `POST /v1/jobs/{id}`, `GET /v1/jobs/{id}/events`,
  `DELETE /v1/jobs/{id}`. "Messages and defaults" has the bodies. An agent that answers 404 to `GET /v1/jobs` can't run jobs.
- **Data over the LAN**: the agent connects to `https://<LAN address>/api/v1/agent/jobs/{id}/data/{conn}`. Address,
  server name, CA and a token for this job alone come over the mutual TLS link when the job starts. The agent makes up
  `conn`, a random id for each stream. Driftwatch answers `101` once the submitter's stream is there, or `503` after 10 seconds.
- **Data over Tailscale** (later): Driftwatch opens the same stream towards the agent, `GET /v1/jobs/{id}/data/{conn}`.

One TCP connection from the worker's kernel is one data stream end to end. Each mount has four (`nconnect=4`), so that a reverse
proxy can use more than one core for them. Nothing is multiplexed on top, so each has
TCP's own flow control and a slow one doesn't block another. Driftwatch copies between the two with fixed buffers.

### Who may open what

- Every request carries `Authorization: Bearer`, never a token in the URL. The submitter sends its key, and for `resume` and
  data streams also the job's resume token, in the header `driftwatch-job-token`. The agent sends the job's agent token.
- Both tokens are random, belong to one job and are stored as hashes. The agent's ends with the job, and Driftwatch makes a
  new one whenever it or the agent restarts. After the end, the resume token is only good for reading the result, for a submitter
  that was away at that moment. A `conn` id works once.
- Cookies are ignored on `/api/v1/*`, and a foreign `Origin` is refused, as for `/mcp`. These are GETs, which the web
  API's `Origin` check lets through.
- When a control stream stops answering pings, Driftwatch also closes that job's data streams.

### LAN or Tailscale

Files go over the LAN. Tailscale comes later, as a setting for each machine. A LAN failure ends the job with an error that says so. It never falls back to
the tailnet, where a relayed connection could be a hundred times slower without anyone noticing.

Driftwatch finds its own LAN address: the published port of the container that serves its public URL, from the local
Docker's container list. Before it uses it, it connects there and checks the certificate and that it reaches itself. If
that finds nothing (the port is published on every address, or there is no local Docker), the UI asks for it.

"Itself" is a request for `/api/v1/self/{nonce}` with a random nonce that only this process knows: another server could have the
same certificate. Driftwatch checks before each job. The agent checks the way too, before it pulls an image, and the job is
`lanUnreachable` if that fails.

## Mounts

The agent creates one Docker volume per mount, named after the job:

```text
driver local, type=nfs, device=:/<random>/<n>
o=addr=<agent>,port=<p>,mountport=<p>,nfsvers=3,proto=tcp,mountproto=tcp,hard,nolock,nosuid,nodev,noresvport,
  rsize=1048576,wsize=1048576,acregmin=1,acregmax=5,acdirmin=1,acdirmax=5,nconnect=4
```

- **`NoCopy` must be set** on the mount. Docker otherwise copies what the image has at that path into an empty volume,
  which would write the image's files into the submitter's folder. Scratch folders have it too: the copy would also set the owner
  and mode of the image's folder, and undo what the keeper did.
- **No mount or scratch folder inside another one.** Docker would make the inner one's mount point in the outer one, so in the
  submitter's files. Such a job is refused.
- `<agent>` is a **fixed** address on the agent's own Docker network, since it is part of the mount: if it changed, a running
  job would hang. The worker's kernel reaches it without a published port **[measured]**.
- **The agent doesn't share another container's network**, such as that of a Tailscale container. When that one restarts, the
  agent keeps the old network: it looks healthy, but nothing reaches it, and the fixed address is gone.
- The `ac…` options keep attributes for at most 5 seconds. The kernel's defaults go up to a minute.
- `nolock`: locks work between the job's processes, not between the job and the submitter.
- Read-only mounts are read-only in Docker **and** refused in the library.
- **The library checks the path.** It is the only one that reads NFS, so it is told `/<random>` (`exportPath` in `open`) and serves
  nothing at another path. `<n>` is the mount's place in the job, from 0. The kernel shares its connections between the mounts of a
  job, so every stream serves all of them.

### Ports that always answer

With `hard`, the kernel repeats a call forever, also after an unmount if there are writes left. A dead mount could hang
processes on the worker until it restarts. So the agent owns a fixed range of ports and **listens on all of them from its
start**, on its fixed address only:

- **A port with a live job** passes its bytes on. While there is no stream to the submitter, the agent accepts the
  kernel's connection and holds it, without reading.
- **Any other port is dead**: it answers each call with `SYSTEM_ERR`, which becomes an I/O error in the kernel **[source: Linux
  6.12, `net/sunrpc/clnt.c`]**. That only takes the call's id.
- After a start, the agent holds every connection until the control server has said which jobs exist (`PUT /v1/jobs`). Until then it
  starts and removes nothing. It needs no state of its own.
- Each job gets the port that was unused the longest: the kernel shares its client between mounts with the same address
  and port. The control server picks it, since only it still knows that after the agent restarts.

### The keeper

Each job has a second, small container, the **keeper**: the agent's own image with another subcommand. It mounts the same
volumes, starts before the job's container and ends after it.

- It makes the scratch folders writable (mode 1777). Docker creates them as container root's, so a job with another uid
  couldn't use them.
- It opens each mount before the job starts, and calls `syncfs` on it after the job has ended.
- It keeps the volumes mounted in between. Docker unmounts a container's volumes when it exits **[source: moby 29.10.2,
  `daemon/start.go`, `Cleanup`]**, and a mount made afterwards wouldn't know about earlier write errors.
- It exits with 0 only if every mount confirmed its writes, with 3 if one didn't, and with 4 if it was told to stop. So its result is
  still there when the agent restarts in between.

### Users

Docker may shift the ids in containers (`userns-remap`): uid 1000 in the job is, say, 201000 for the worker's kernel, and
that is what NFS sends. The agent reads the shift from its own `/proc/self/uid_map`, since it runs under the same Docker
**[measured]**, and tells the library.

- **A job has the submitter's uid and gid**, or the image's own user if it asks for that (`dw run --user image`, `JobBuilder::image_user`). Either way its
  processes have one uid and keep it: they have no capabilities, and can't gain privileges.
- The library shows files that the submitter owns as owned by the job's user, and all others as `nobody`.
- The library accepts calls from the job's user, from container root (the keeper), and from the worker's root or without a user
  (Docker's mount). It refuses all others.
- So the agent must not run with `userns_mode: host`: it would report no shift, and every job would fail to open its mounts with
  "Stale file handle" **[measured]**. It says that it isn't ready then.
- Every access is made by the submitter's process, so the operating system decides, with the submitter's groups.
- **One exception: the mode of the submitter's own files.** A program may write through a descriptor to a file that it made
  read-only, but NFS has no open files, and the library may have to open it again. If only the mode is in the way, it adds the
  owner's read and write permission, opens the file and puts the mode back. What a program may open is still decided by
  `ACCESS`, which goes by the mode. A read-only folder has no exception: there are no writes to lose, and not even a mode may
  change in it.
- New files belong to the submitter. A `chown` to anyone else fails, as it would for the submitter.
- **Images that start as root and then switch to another user don't work with `user = image`**: switching needs a capability. Many of them don't switch if they
  aren't started as root, so they may work as the submitter.
- **Ids that don't exist in containers.** With `userns-remap` they have 65,536, from 0 on, and Docker's only error is "chown /dev/stdout: invalid argument". The
  agent knows the range, and refuses a submitter with a higher uid or gid before the image is pulled. For an image's user, which can be a name, `docker-jobs`
  explains Docker's error.

**The image's own user isn't known before it calls.** An image can have a number, a name that only its `/etc/passwd` explains, or nothing, which is root. What
the worker's kernel sends for a job **[measured]**:

| Who calls | With a shift of 200000 | Without |
|---|---|---|
| Docker's mount | 0 or no user | 0 or no user |
| The keeper, and an image without a user | 200000 | 0 |
| `USER 5678` | 205678 | 5678 |
| A name with uid 1234 | 201234 | 1234 |

So with `user = image`, **the first caller that isn't root is the job's user, for the whole job**, and all others are refused. With a shift it has to be one of the
ids that containers have.

- That is as strict as with the submitter's uid: one user, and root. Before the job's container starts, only Docker and the keeper use the mounts. If anybody
  else came first, the job would be refused its files, and nothing worse.
- A uid is only what the caller says. What keeps others out is the export path and the file handles, which are random.
- Until that first call, files look like container root's. The mounted folder itself can still do so for a few seconds after it, from the
  kernel's cache, if nothing inside it was opened yet. It doesn't matter for what the job may do.

### Staying inside the folder

The library resolves every path with `openat2` and `RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS`, from a directory handle that
was opened when the job was submitted. Symlinks are sent as they are and resolved in the job's own file system, so one
that points outside leads nowhere.

File handles are random numbers from a table in the library. An entry holds its parent's handle, its name, and the device,
inode and time of creation it had:

- To use one, the library follows the parents up, opens the path and compares the three. A difference is `ESTALE`.
  So a folder can be renamed without touching what is below it.
- Device and inode alone aren't enough: on ext4, a file that was deleted and made again had the same inode number 200 times out of
  200 **[measured]**, and a job's old descriptor would have written into the new file. The time of creation comes from `statx`. A
  file system without one falls back to device and inode.
- Open descriptors are a small cache on top, never one per handle: 1,024 is a common limit.
- At most 1,000,000 entries. Then the least used ones that aren't open go, and the kernel looks them up again.

### Repeated calls

After a broken connection the kernel repeats calls that may have run already. A second `rename` or `mkdir` would then
fail, and the job would see an error that never happened. A write is worse: a call that the library has already received
still runs after its stream broke. If it is slow, the repeat and even a newer write to the same place can come first, and
then old data replaces new without an error **[measured]**.

- The library keeps the last 131,072 answers of calls that change names (`CREATE`, `MKDIR`, `SYMLINK`, `REMOVE`, `RMDIR`,
  `RENAME`), of `SETATTR` and of `WRITE`, across the job's connections. The kernel only repeats calls that had no answer yet. The key is the
  call's id, its procedure and a hash of its arguments with their length. For `WRITE` only the first 256 bytes are hashed, which
  hold the handle and the offset. The kernel's own NFS server does the same **[source: Linux 6.12, `fs/nfsd/nfs3proc.c`, `cache.h`]**.
- A repeat gets the stored answer. A repeat of a call that still runs waits for it, and a running call is never dropped from the list. So each call runs once, whichever copy
  comes first.
- Reads simply run again.

### What works differently from a local disk

- **Small files are slow**: each open is a round trip. Builds and temporary files belong in **scratch space**, a folder on
  the worker's own disk that is deleted with the job (`--scratch /build`).
- **Changes show up with a delay of up to 5 seconds** on the job's side. The job's own writes arrive on close or `fsync`.
- No hard links, FIFOs or device files; the library refuses them with `EPERM`. No extended attributes, no inotify.
- A file deleted while open becomes `.nfs…` until it is closed. A killed job can leave one behind. The library removes those
  that this job's own `RENAME` calls made, no others.
- No live SQLite databases: locks don't reach the submitter.

### Finished means finished

An app reads the results as soon as the job is `done`, so all writes must have arrived. When a file is closed, the kernel
sends its writes first **[source: Linux 6.12, `nfs_file_flush`]**, but writes through `mmap` can come later. Neither
an unmount nor a closed connection proves anything: Docker detaches a mount without waiting **[source: moby/sys
`mount_unix.go`]**, and the kernel also closes a connection that was idle for 5 minutes **[source: `xprtsock.c`]**.

The end of a job, in this order:

1. The job's container exits.
2. The keeper calls `syncfs` on each mount. It waits for the writes and returns errors since the mount was opened **[source:
   `fs/sync.c`, `fs/nfs/write.c`]**. An error, a keeper that died, or 60 seconds without a byte of progress is `failed` with
   `writesUnconfirmed`.
3. The library syncs the files that were written to disk. In memory there is nothing to sync. It doesn't do so for each NFS COMMIT, since a local `close` doesn't
   either. If that fails, the job is `failed` with `writesUnconfirmed`. The library keeps the first result: a second sync would
   succeed, since the operating system reports such an error once.
4. The job's port goes dead.
5. The containers and volumes are removed, and the job is `done`.

The agent does steps 1 and 2 by itself and then reports `ended`. Steps 4 and 5 are its answer to `DELETE /v1/jobs/{id}`, which
the control server sends after the library has confirmed step 3. Until then the containers stay, so their logs can be read. The
library is asked to sync only after the last log line, so its answer also says that it has the whole log. A job that failed isn't asked. If
Driftwatch can't say that the submitter has the log up to its end, `exit` has `logIncomplete`, and `dw` says so. For a job that was
cancelled or whose key was revoked it is left out: it was stopped, and so was its log.

Before the `DELETE`, Driftwatch also stores the end of the log ("Stored logs").

The port goes dead before the volumes are removed: Docker deletes a volume's folder with everything in it, which must never
reach the submitter's files through a mount that is still there.

A job that is `cancelled` or `lost` starts with step 4, after at most 3 seconds for its log. Otherwise a killed process can hang while it
writes. At its `timeout` the agent makes the port dead and kills the containers by itself, and they too stay until the `DELETE`.

### Stored logs

Docker deletes a log with its container, so Driftwatch reads the end of it right before: the last 1 MiB, once, for every job that had a
container. Until then a log is only on the worker. It uses routes that every agent has:

- `GET /v1/logs` with `tail` gives the last lines. It is asked for 2,000, then for as many as it takes by the length of those, then for as
  many as 1 MiB can have. Docker counts the parts of a line over 16 KiB as lines **[source: moby 29.10.2, `copier.go`]**, so fewer lines
  than were asked for don't prove that there are no more.
- The agent gives the container's state once more when its log has ended. Docker closes the log before it says that the container has
  stopped **[source: `daemon/monitor.go`]**, so nothing is missing then.
- **A container that still runs is followed**, and would never end. So Driftwatch asks `GET /v1/logs/range` for the newest line, and stops
  at that one. Paging back with that route doesn't work: Docker picks the last lines first, and looks at `until` after that **[source:
  `loggerutils/logfile.go`]**.
- **The log is read before the agent gets a new list of jobs**, not only before the `DELETE`. After a restart, a job whose end is decided
  isn't in that list, and the agent removes what isn't in it.
- Reading may take 30 seconds, and 3 if the job should be gone at once. After that the job is removed all the same. Only an agent that
  can't be reached is waited for, as for the removal itself. If the machine is back after its job was `machineLost`, the log is stored then.

Two things are stored with it. `startCut`: there was more before it. `endMissing`: it couldn't be read up to its end. A log of a job that
was cancelled ends where it was read, which isn't `endMissing`.

A submitter that was away when its job ended gets the rest of the log from what is stored, and then the result.

## When something breaks

| What | Then |
|---|---|
| A data stream breaks | The agent closes the kernel's connection once. The kernel connects again at once. It only waits, from 3 seconds on, after an attempt that failed. The agent holds that connection until there is a new stream, and the kernel repeats its calls. |
| Driftwatch restarts (a deploy) | Both sides connect again. The container keeps running and waits on its next file access. A job that is still mounting its files goes on too, after up to half a minute: Docker says nothing about a container while its mount hangs, so the agent's first answer takes that long, and only then does the agent get a token that Driftwatch knows. |
| The submitter is away | The job waits on its files. After 2 minutes it is `lost`. The clock starts again when Driftwatch itself restarts. |
| The submitter's process ends | The job is `lost`: its file handles are gone. |
| The library can't reach Driftwatch | It tries again, for 10 minutes from when it last heard of it. Then `wait` returns an error: nobody knows how the job ended. |
| The agent restarts | Its ports hold all connections until Driftwatch has given it the running jobs again, each with its port, its `timeout` and a new token. `timeout` counts from the container's start, which Docker knows, so no deadline is stored. A job whose container wasn't started yet fails with `internal`. |
| Docker on the worker is upgraded | That replaces its socket, and a container that mounts the file keeps the old one. `docker-jobs` ends after 30 seconds without Docker, and its restart policy gives it the new one: the job goes on. If the agent's way to Docker's list and logs has the old socket too, the rest of the job's log is missing (`dw` says so), and the job ends a minute later. |
| The worker loses power | `failed`, `machineLost`: the agent sees that the container was started before the machine was. Never run again by itself: a job may not be repeatable. |
| The worker stays away | After 10 minutes `failed`, `machineLost`. What is left there is removed when it is back. A job that waits for the machine waits until `startWithin`. |

The container isn't paused while it waits. The cgroup freezer can't freeze processes that wait on a dead mount, and they
have stopped anyway.

**While a job waits with unwritten data, other programs on the worker write slowly.** The kernel has one limit for all data that isn't
written yet, by default 20% of the available memory. A job that writes fills it while its files can't be reached, and then
the kernel slows down everyone who writes to any disk: it only leaves them "a pipe to go through" **[source: Linux 6.12,
`balance_dirty_pages`]**. In the virtual machine, 1 to 5 MB/s were left **[measured]**. It ends when the files are back or the job is over.

For the same reason, **don't submit from the worker itself**. Its mount then waits for the submitter, which waits for the mount: after an
outage of 20 to 120 s, 4 of 6 such jobs got stuck, two of them for over a minute and the others for as long as the test watched
**[measured]**. Nothing refuses it.

## Starting containers on the worker

Creating a container means root on that machine: Docker can mount any path, and so can a volume with
`type=none,o=bind`. The agent faces the network, so it doesn't get that power.

**`docker-jobs`** is a second process with Docker's socket: the same image with `DRIFTWATCH_MODE=docker-jobs`, no network, and
only a Unix socket towards the agent. It never passes on a body that it was sent. It takes a job description and **writes
Docker's requests itself**:

- It only touches containers and volumes named `driftwatch-job-<id>…` that have the label `driftwatch.job`. It refuses a name
  that exists: Docker would hand out the old volume.
- NFS volumes have exactly the options above, with the one address and port range from its own settings.
- Always: `no-new-privileges`, all capabilities dropped, memory, CPU and pids limits, no host namespaces, devices or bind paths,
  no restart policy, rotating logs.
- It removes containers together with their anonymous volumes, which an image's `VOLUME` makes.
- It pulls images, and refuses one for another architecture with a clear reason. Docker itself only warns. If a tag can't be
  pulled but the image is there, the job uses that one and says so in `detail`. A digest that is there isn't pulled.
- It refuses fields that it doesn't know, since the job would otherwise run differently from what was asked for.
- It passes a login on only to the registry of the job's own image ("Logins for private registries").

`DRIFTWATCH_JOBS_DOCKER` points the agent at its socket. Without it, an agent can't run jobs, and the switch in the web UI says
why. Workers need rootful Docker: a rootless one can't mount NFS.

### The job's network

A job reaches **the internet but no private address**, or nothing with `network = none`. Without that rule, a small
machine that keeps its containers off the LAN would lose that protection: a broken-into app could start a job on the
worker and reach the LAN from there.

Job containers use a Docker network of their own, `driftwatch-jobs`, where containers can't reach each other. The worker's
firewall refuses what it sends to private, link-local and tailnet addresses, and to the worker itself. `docker-jobs`
refuses to start jobs if that network doesn't exist, isn't a bridge, or lets containers reach each other
(`com.docker.network.bridge.enable_icc` has to be `false`). It can't check the firewall.

### Setting up a worker

Once per machine, together with the agent's update:

1. `docker-jobs`, and its socket for the agent. The socket has mode 0600, so both run as the same user. `docker-jobs` needs the
   group of Docker's socket, no network, and its default host name, by which it finds the image for the keeper.
2. A Docker network of its own for the agent, with a fixed address.
3. The network `driftwatch-jobs` and its firewall rules.

`deploy/worker` has all of it, and the README says how to use it.

- **The rules are an nftables table of their own**, loaded before Docker starts. They go by the bridge's name, so they work before the bridge
  exists, Docker leaves them alone, and what they refuse stays refused. If loading them fails, jobs still run: nothing checks that.
- **With the agent on its own network, Tailscale passes on port 7443** (`TS_SERVE_CONFIG`), and no other. It stores that, so an agent that goes
  back to sharing Tailscale's network isn't reachable until `tailscale serve reset` and a restart.

## Keys

Settings → Job keys, like MCP keys: a name, the machines, an expiry, and limits ("Limits"). Shown once, stored as SHA-256.

`dwjob_` and then base64url of: a version, 32 random bytes, the public URL, the LAN address, and the SHA-256 of the CA
certificate if it isn't a public one. So **a key is all a client needs**: containers often can't look up a LAN name, and
don't trust a private CA.

- The library connects to the LAN address with the public URL's name for TLS, and uses the name if that fails.
- With a CA hash in the key, it gets `/api/v1/ca` over a connection it doesn't trust yet, compares the hash, and only
  then sends the secret, over a new connection that is verified with that CA. A new CA needs new keys.
- The private CA is the one in `DRIFTWATCH_OIDC_CA_FILE`, if the public roots don't verify the public URL.
- A key may submit jobs, and see and cancel its own. Nothing else, and no other kind of key or cookie can submit jobs.
- Revoking a key ends its jobs. When a key expires, its jobs go on, but it can't submit new ones.
- A wrong key is answered after a second. There is no lockout: containers behind one proxy can share an address, and one
  broken app shouldn't stop the others. The secret has 256 bits.
- Given as `DRIFTWATCH_JOB_KEY`, `DRIFTWATCH_JOB_KEY_FILE`, or by an app from its own settings. `dw login` asks for it
  without showing it and stores it with mode 600. Never as an argument ("The command line").

### Limits

CPUs, memory and run time, for each job: of the machine, and of the key. The lower one counts. A key also has a number of jobs that may wait
or run at the same time, 20 unless it is changed. A limit that isn't set is none.

- **Asking for more is refused** (`notAllowed`), never reduced: a job that was made for 8 CPUs shouldn't quietly run with 2. The message says what the
  limit is, and whether it is the machine's or the key's.
- **A job that doesn't ask** gets the usual default or the limit, whichever is lower. So a limit above 24 hours only matters to jobs that ask.
- **A limit above what the machine has** is never passed on as if somebody had asked for it: the job gets what it would without one.
- **If a limit changes while a job waits**, what the job asked for stands, as with all other changes to a key or machine. What it didn't ask for
  follows the limits at its start. A job that runs keeps what it has.
- What a job got is stored when its agent gets it. The agent keeps nothing, and is told the run time again after a restart: without that, a restart would
  lift the limit.
- Driftwatch applies the limits and fills in the values, so agents need no update.
- Keys and machines from before limits have none, and their keys 20 open jobs. A key whose limits can't be read, such as after going back to an older
  version, may do nothing. A machine's limits would be ignored by that version.

### Logins for private registries

Stored in the web UI, for a registry and a path, such as `ghcr.io/example`. Each key lists the logins that its jobs may use, and has none by default.

- **An image under a login's path needs a key with that login**, or it is refused (`notAllowed`), also if the image is on the worker already or is a public one. An image under no
  login's path needs none. The refusal doesn't say which login it is.
- **Whole parts of the path count**: `ghcr.io/example` is for `ghcr.io/example/app:1`, and not for `ghcr.io/example2/app`. Names are read as Docker reads them, so `example/app` is
  `docker.io/example/app`, and `debian` is `docker.io/library/debian`. A login has to have a path: one for all of Docker Hub would keep every other key from `debian`.
- **If two logins fit, only the longer path counts.** So a login for `ghcr.io/example/secret` takes that image away from keys that only have `ghcr.io/example`.
- **It is checked twice**: when the job is submitted, and at its start with the logins and the key as they are then. Unlike with limits, a job that waits loses what its key has lost.
- **Only the pull gets the login.** It goes to the agent in `StartJob`, from there to `docker-jobs` in `Pull`, and from there to Docker in `X-Registry-Auth`. Each of them checks that it is for this
  image: Docker itself compares only the registry, and that only in one of its two image stores. It isn't in what makes the container, and isn't stored on the worker.
- **It is never sent to an agent or `docker-jobs` that doesn't know it** (`logins` in `GET /v1/jobs`). The job fails at once with `machineNotAccepting`. It doesn't wait, so that those after it can run.
- **Docker's error for a pull with a login isn't passed on**, since a registry can write anything into it. There are three texts instead: no image for this architecture, the login wasn't taken or there
  is no such image, and another reason, which is in Docker's own log on the worker.
- **Stored as plain text**, like the power button's login: the same database has the CA's private key. Neither the user name nor the password goes back to the browser, into a log or to MCP.
- **Deleting a login takes it from every key**, and its images are then like any others: every key can run those that are still on its machines. Replacing it keeps the keys.
- **Not caught**: an image that somebody has tagged by hand under another name. And from containerd's source, not tried: Docker doesn't fetch again what it has. So somebody with a key, a registry of their own and the
  digest of a private image could probably run that image under another name, if it is on the worker.
- After going back to an older Driftwatch, keys with logins can't be read, so they may do nothing. That version doesn't check any path either.

## Power

A power button does the same for on and off, and "away" only means that the machine doesn't answer over the network. A
person can judge that before pressing. The queue can't, so it is stricter than the UI:

- **It is off until it is switched on** for a machine ("Turn on for jobs"), which needs power control. Removing power control switches it off.
- Only a job whose submitter is there turns its machine on.
- It presses only if Driftwatch turned the machine off itself (phase `Off`), or the machine has been away for 10 minutes
  without a break while Driftwatch was running. Until then the job waits and says why. A machine that refuses a connection isn't away: it is on,
  and only its agent isn't there.
- One press per job at most. If the machine isn't there within the 10 minutes that `power` allows, the job fails with
  `machineDidNotStart`. `startWithin` goes on counting meanwhile.
- **After a failed start nothing is pressed** until the machine was seen online, or somebody presses in the UI. The other jobs wait until their
  `startWithin`. Otherwise each of them could press after another 10 minutes, and shut down a machine that is on but unreachable.
- **A press is stored before it is made**: with the job, as the time when a job turned the machine on, and as a start that isn't confirmed. So a
  restart at any moment doesn't lead to a second press, neither by this job nor by another one. At worst nothing was pressed, and the job fails.
- **Without an answer from the button, it counts as pressed.** Only if surely nothing was pressed, such as with a wrong password, does the job try
  again. If a press in the UI gets no answer, no job presses either until the machine was seen online or a press in the UI got one.
- `power` gives its refusals as types, not only text: wait for "still shutting down" and "already starting"; never press for
  "its agent doesn't answer". The queue and the UI share one lock, and both ask the machine right before the press.
- A machine that is on but unreachable for over 10 minutes would still be shut down by the press. Only a control that can
  read the power state rules that out. None can yet, so this risk is accepted for now. Once one can, its answer replaces
  the 10 minutes.
- Without power control, a job for a machine that is off waits for it until `start_within`.

**Turning it off again** has a switch of its own ("Turn off afterwards"), also off at first and only with power control. All of this has to be true:

- **A job turned it on**: the time of that press is stored, and the machine started within 10 minutes after it. Otherwise somebody else did, and
  it stays on. The job doesn't have to have run: the machine is still Driftwatch's to turn off if it was cancelled, lost or out of time.
- **No job waits or runs there**, also none whose submitter is away, and nothing of one is left on it.
- **10 minutes have passed** since the last job ended and the machine was there. After a restart of Driftwatch, or when the switch is turned on, they
  start over.
- **Nobody has logged in since**, known or not. That comes from the host data (docs/HOST-ALERTS.md), which is read again right before the press. If a
  machine should have host data and it can't be read, or its collector has stopped, the machine stays on. Without any host data, nobody can
  know, and the switch says so. A collector writes every few seconds, so a login in the last moments before the press can be missed.
- **Nobody has used the power button in the UI since.** Whoever does takes over, and the queue then leaves the machine alone.

The press is stored before it is made, in the same step that checks that no job has come. It happens **once for each time that a job turned the
machine on**: if the machine is still on afterwards, it stays on, since a second press could turn it on again. Only if surely nothing was pressed is it
tried again. It needs the agent's answer right before it, and shares the lock and the refusals with the UI.

A job that comes while the machine shuts down waits, even if the agent still answers, and turns the machine on again after that.

## The library

[JOBS-INTEGRATION.md](JOBS-INTEGRATION.md) is the guide for apps that use it. This is how it is made.

```rust
let client = driftwatch_client::Client::from_env()?; // or Client::new(key)
let mut job = client
    .job("ghcr.io/example/worker@sha256:…")
    .on("desktop")
    .args(["process", "/in", "/out"])
    .env("QUALITY", "high")
    .mount("/in", Files::dir("/data/in").read_only())
    .mount("/out", Files::dir("/data/out"))
    .scratch("/tmp")
    // .image_user() // instead of this process's uid and gid
    .timeout(Duration::from_secs(3600))
    .submit()
    .await?;
while let Some(event) = job.next().await { /* state, log line */ }
let exit = job.wait().await?;
```

- `Files` hides NFS. Each mount is a folder on a disk (`Files::dir`) or one in memory (`Files::memory`, see below). Neither Driftwatch nor the worker
  knows which.
- Dropping `Job` cancels it.
- **Each log line comes once**, also after a break. A line's time alone can't say where to go on: Docker takes it before it stores the line,
  and separately for stdout and stderr. So whoever connects again asks for one second more and leaves out as many lines as it had of that
  (`driftwatch-proto`, `log.rs`).
- Crates: `driftwatch-proto` (messages), `driftwatch-client`, `driftwatch-cli` (binary `dw`), in a workspace with the
  server. Apps use the client as a Git dependency on a tag. Few dependencies, rustls on aws-lc-rs, no server code.
- Protocol messages have a version, and unknown fields are ignored: apps, control server and agents are upgraded
  separately.

### Files in memory, and encrypted data

**Unstable** until an app uses them, so they are in `driftwatch_client::unstable`.

```rust
let input = Memory::new(1 << 20); // at most so many bytes
input.write("settings.json", settings)?;
input.source("film.mkv", size, move |offset, buf| blob.read_at(offset, buf))?; // such as one that decrypts
let results = Memory::new(64 << 20);
// .mount("/in", Files::memory(&input).read_only())
// .mount("/out", Files::memory(&results))
// .mount("/data", Files::dir("/data"))
job.wait().await?;
for entry in results.list() { encrypt(results.reader(&entry.path)?)?; }
```

- **Nothing of either gets to a disk of the submitter**, unless its system swaps, hibernates or makes a core dump. The library doesn't lock its memory, since most systems allow
  only a few MB of that. On the way, the data is in the memory of Driftwatch, nginx and the worker ("Security"), and the worker may swap too.
- **A `Memory` is one folder**, also after the job, and the results of one job can be the input of the next. A rename from one mount to another fails with `EXDEV`, as between two folders.
- **Its limit is a full disk for the job.** What counts are the sizes of all files, rounded up to 4 KiB and with their holes, and 1 KiB for each file, folder or link, 2 KiB with a read function. So neither
  names, empty files nor holes get around it. A file that was deleted while it is open counts until it is closed.
  - A write is stored whole or refused. A program often hears of that only when it closes the file. If it doesn't look, the job still ends as `failed` with `writesUnconfirmed`.
  - Calls on their way aren't in the limit: at most 16 for each connection, with 1 MiB each.
  - **Freed memory can stay with the process.** glibc has a heap for each of several threads and keeps what is freed there. An app that runs for long and has a `Memory` for each job
    can end up with several times the limit. `malloc_trim(0)` after a job gives it back, and Driftwatch does that after each test.
- **A read function** is given a place in the file and a buffer, as `FileExt::read_at`. The job can't write to such a file: many formats make a nonce from a block's number, and writing a block again would use it twice.
  - **The job gets an I/O error and never wrong data** if the function fails, ends too early, says more than it was asked for, panics, or takes longer than 60 seconds. What it does then is up to its program, so the job can still be `done`.
    The library can't tell whether the program wanted that data, since the kernel reads ahead.
  - **A slow one stops nothing else.** Every other call has one of 16 places of its connection, and the kernel sends the calls of all mounts over the same connections. So a few blocked reads would stop the job. Theirs take no place.
  - They run on threads of their own, at most 4 at once for each file and 32 for each job. Tokio waits for its own threads when an app ends, so a function that never returns would keep the app from ending.
  - One that took too long keeps its thread, since it still runs. Once all 4 of a file do, its reads fail at once, until one returns.
  - `Job::wait` doesn't wait for them: they change nothing.
- `.nfs…` files that the job's kernel left behind are removed here too, before `Job::wait` returns.
- Names of files aren't logged, also not as `debug`: an app may write its log to the disk.

## The command line

`dw` (`crates/driftwatch-cli`) is the library with arguments:

```sh
dw login
dw run --on desktop -v ./videos:/data[:ro] [--scratch PATH] [-e NAME[=VALUE]] [--network internet|none] [--cpus 2.5]
       [--memory 4g] [--timeout 2h] [--start-within 10m] [--user image] [-w PATH] [-q] IMAGE [COMMAND…]
```

- Everything after the image is the container's. Its output goes to stdout and stderr. What `dw` says itself goes to stderr with `dw: ` in
  front; `-q` leaves out what isn't a problem. There is no stdin and no terminal.
- `--user image` runs it as the image's own user ("Users"). It takes no ids: without it, the job has those of whoever runs `dw`.
- `-v` takes folders only. One that doesn't exist is an error. `-e NAME` takes the value from `dw`'s own environment, which keeps it out of
  the list of processes. Times and sizes need their unit.
- **Ctrl-C** (also SIGTERM and SIGHUP) cancels the job and waits until it is gone. A second one leaves at once. Signals that were ignored when `dw`
  started stay ignored, so `nohup` works. If nobody reads stdout any more, as in `dw run … | head`, the job is cancelled too.

| Exit code | |
|---|---|
| The container's | The job is `done`: it ended by itself, and all its writes have arrived |
| 125 | It didn't end well, or there was no job: wrong arguments, no key, refused, `failed`, `lost`, cancelled by somebody else |
| 120 | Nobody knows how it ended: no connection for 10 minutes, or a second Ctrl-C |
| 130, 143, 129 | Cancelled by Ctrl-C, SIGTERM or SIGHUP, and gone |
| 141 | Cancelled since stdout was closed |

A container can end with these too. The last line that starts with `dw: ` says which it was. If the end of the log may be missing, the line
before it says that, also with `-q`.

- **The key** is stored in `driftwatch/job-key` in `$XDG_CONFIG_HOME` or `~/.config`. `dw` refuses it if others can read the file. The two
  environment variables go before it. `dw login` takes the key from the terminal or a pipe, and asks Driftwatch what it is good for. One that is
  refused or expired isn't stored; if Driftwatch can't be reached, it is stored unchecked.
- A key among the arguments is refused before they are read, since an error would quote it.
- Log lines are text: what isn't UTF-8 is replaced, and a line ends after 16 KiB, which `dw` mentions. Results belong in a mount.
- It needs Linux and glibc. Releases have it for amd64 and arm64. It isn't in the image.

## Data

New tables (the schema only grows):

- `job_keys`: like `mcp_keys`.
- `job_machines`: machine, accepts jobs, limits, whether jobs turn it on and it is turned off afterwards, and when a job turned it on.
- `job_starts`: machines that were turned on for a job and not seen online since.
- `job_stops`: machines that were turned off after their jobs, and after which start.
- `jobs`: id (random), key, machine, image and its digest, state, reason, times, exit code, mounts (paths in the
  container only), agent port, export path, what it asked for and what it got of CPUs, memory and run time, and the hashes of the resume and agent tokens. Kept 30 days.
- `job_logs`: the end of each job's log, at most 1 MiB, kept 30 days and at most 100 MiB in total. Over that the oldest logs go first, and
  their jobs stay in the list. Whatever a job prints is in there, and can be read by everybody who is signed in to the web UI. MCP and job
  keys don't get it, except for a job's own submitter as above.

- `registry_logins`: registry and path, the login as plain text, and when it was added and last replaced. Keys have the ids, which are never used again.

Old jobs and logs are deleted once a day, and when Driftwatch starts. A job of which something may be left on its machine stays, but isn't
shown any more.

Environment variables can hold secrets: they stay in the submitter, which sends them when the job starts. Driftwatch
stores their names only. Arguments are stored until the agent has the job, then deleted.

What may grow later is JSON in one column, since a table can't get new ones. A machine with a job that waits or runs can't be
removed.

## Web UI

- **Settings → Agents → a machine → Jobs**: accept jobs, turn on for jobs and turn off afterwards (both only with power control), limits, and why the machine can't run any. Later: LAN or Tailscale.
- **Test**, in the same dialog: a small mount that Driftwatch itself submits. See below.
- **When a machine is turned off, or why it stays on** is on the Jobs page, on the machine's own page and beside the switch. That no job turned it on is said only
  beside the switch.
- **Settings → Job keys**: the keys with their limits, and Driftwatch's address on the LAN. A new key is shown once, with `dw login` beside it and never a
  command that has the key in it. Below are the registry logins: their paths, how many keys may use each, and never what is in them. The question before a key is revoked says how many jobs that ends. Changing the address doesn't change keys
  that exist: they try the old one, then the public URL.
- **Jobs**: what waits and runs, and what ended in the last 30 days, in pages. The page asks again every 3 seconds while it is open and its tab
  is visible. A job that waits says why: its machine is starting, can't be reached or isn't ready, or why it isn't turned on, how many jobs are before it, or its submitter is away. Each
  job has a page of its own with how it ended, its settings, the CPUs, memory and run time that it got, and its log, which is live while it runs and the stored one afterwards. The log says
  if its start is cut off or its end is missing, and if there is none, why. Cancelling asks first. The arguments are nowhere: they aren't
  stored.

### The Test button

It shows the LAN address, the response time of the control link, how fast the machine reads and writes one file of 32 MiB, and how many files of 4 KiB it reads
and writes each second. If something doesn't work, it says which part: Driftwatch, the machine, the LAN address, the mount, reading, writing or the small files.

- **It is a small job.** Driftwatch is the submitter and serves the files from its own memory, in a `Memory` of 40 MiB. The container is the agent's own image, so nothing is pulled. It has no
  network and no capabilities, and a read-only root. `docker-jobs` decides what runs in it, whatever the request says.
- **An app's own job can be slower**, since its files take one way more: from the app to Driftwatch.
- **What is read was never on the machine before, and every write is synced**, so the numbers aren't those of its cache. It writes the inverse of what it read, and
  Driftwatch compares the checksum: every byte went both ways.
- **It never waits.** It is refused while a job waits or runs, while something of an earlier one is left, and while the machine shuts down. Otherwise it begins at once or fails. So it never
  turns a machine on. It works also if the machine doesn't accept jobs, to try it first.
- **A job that comes meanwhile waits**, and says why. The machine isn't turned off during a test, and its 10 minutes start over afterwards.
- **It is a marked row in `jobs`** (`test` in `spec`). Everything that keeps jobs apart, and removes what is left after a restart, goes by these rows, so a test needs none
  of its own. Lists, keys and their limits leave it out, and the row goes with the last of it on the machine.
- **After a restart of Driftwatch it is over**, and the agent removes what it has of it. After a restart of the agent it goes on. Its result is in memory only, the last one of each
  machine.

## Changes to existing rules

`CLAUDE.md` has invariants that this changes, on purpose:

- *Agents never dial out* → only when the control server says so for a job, to the address and with the token it gave.
- *The agent is read only* → with `DRIFTWATCH_JOBS_DOCKER` it can start job containers, through `docker-jobs`.
- *Agents are stateless* stays. A running job is in Docker (names and labels) and in the control server's database.
- *MCP is read only* stays. There are no job tools.
- **Job containers are left out of other features.** Agents mark them with their job's id, in the field `job` of `ContainerInfo`, and
  leave them out of usage and sizes. Driftwatch drops the marked ones where it reads a machine's list, so they aren't in the machine list, and
  don't count for container rules, log rules, image updates and matches held for an upgrade. MCP doesn't show them or their logs. In the
  web UI they are on the Jobs page, and as a number beside their key.
  - A container is a job's if it has the label `driftwatch.job` and the name that goes with that id. An image can have any label, and with the
    label alone it could hide its container from every rule.
  - An agent from before jobs doesn't send the field, and has no such containers.
  - The agent's list and log routes still have them: that is how a job's log gets to its submitter.

## Security

| Who is compromised | What they get |
|---|---|
| A job key | Containers on that key's machines, with internet access, from any image, also private ones that are already there, unless there is a login for their path that the key doesn't have. It also answers the worker's **kernel** as an NFS server, which is a way to attack it. Nobody's files. |
| A job's container | The job's folders, with the submitter's rights. The internet, no private addresses. |
| The worker | The folders of jobs running on it, while they run. The registry logins of the images that it pulls. |
| Driftwatch or nginx | Can read **and change** the folders of running jobs, since the data passes through them unencrypted. Job containers, through the agents. Driftwatch also has every registry login. |
| The agent | Job containers, within what `docker-jobs` allows, and the folders of running jobs. The registry logins of the images that jobs pull from then on. Not root on the worker. |

## Speed

Measured on a desktop with nginx 1.31.11 (one worker, TLS with ChaCha20, HTTP/1.1 downloads): 340 MB/s with nginx's default
buffers, 920 MB/s with 128 KiB ones **[measured]**. h2 did 323 and 1,020, h3 322 and 380. Gigabit carries about 110 MB/s.
These are downloads in one direction through one TLS connection on a fast machine, not upgraded streams on a small
board, so they only say what limits nginx.

File data from an app on the control machine is encrypted twice and decrypted once there. On a small ARM board without AES
instructions this is the limit: 25 MB/s for writes and 21 for reads with nginx's default buffers, 50 and 39 with 128 KiB ones
**[measured]** ("Prototype results"). The ways out need some configuration, against requirement 4:

- **Larger buffers in nginx**: two lines on the control machine, `proxy_buffer_size 128k` and `proxy_buffers 4 128k`. **Decided.** The
  first alone keeps nginx from starting.
- A Unix socket for apps on the same machine: a mount for each app, and no encryption on that part.

## Build order

0. **Prototype**, thrown away. **Done** on 2027-01-01, with the results below. What it had to prove:

   In a virtual machine (the worker's distribution, rootful Docker, `userns-remap`), with streams that can be cut:
   1. An NFS server in user space, mounted by Docker through a stream: ids, `NoCopy`, scratch space as uid 1000.
   2. `mmap` writes, 6 idle minutes, exit: the keeper reports success only when all of it has arrived, and an error when
      the submitter refuses a write.
   3. `mkdir`, `rename` and `remove` in a loop while streams are cut: no false errors.
   4. The submitter killed during a large write, the agent restarted during a job and after one: no stuck process or mount.

   On the real machines, with their usual services running:
   1. The worker's agent network reaches the control machine's public port over the LAN.
   2. A stream through nginx twice, with its default `proxy_buffer_size` and with 128 KiB: MB/s for reads and for writes,
      10,000 small files, and the control machine's CPU use. There is no pass mark. The numbers decide whether the larger
      buffer is worth its configuration.

   Point 3 with four connections per mount, and the contents of a file that was being written while the agent restarted,
   were tested afterwards: see "With four connections per mount".
1. **A job end to end**, on a machine that is on, one at a time, LAN only: protocol with resuming, library with `Files::dir`,
   `dw run`, agent with its ports, keeper, `docker-jobs`, keys and the switch in the web UI, job containers left out of other
   features.
2. **Everyday use**: queue, turning on, then turning off, limits, the Jobs page with stored logs, the **Test** button,
   `user = image`. **Done** on 2027-01-01.
3. **Later**, in this order: a restart during a mount (**done** on 2027-01-01), logins for private registries (**done** on 2027-01-01), `Files` for memory and encrypted data (**done** on 2027-01-01). Tailscale waits until it is needed.

## Prototype results

### In a virtual machine (2027-01-01)

Debian 13 with kernel 6.12.123, rootful Docker 29.10.2, `userns-remap` to 200000, `nfs3_server` 0.12.1 with changes. All
**[measured]** unless marked.

| Claim | Result |
|---|---|
| Docker mounts the folder through a stream, on the agent's fixed address, without a published port | Holds |
| The agent reads the id shift from `/proc/self/uid_map` | Holds: `0 200000 65536` |
| Ids, access and new files as under "Users" | Holds. The mount itself comes from uid 0 and once without a uid, the keeper from 200000, the job from 201000: the library has to accept all of them |
| `NoCopy` | Holds. Without it, Docker refused to start the container, since the library refuses its `chown` |
| Scratch space as uid 1000, made writable by a keeper without capabilities | Holds |
| `mmap` writes, over 6 idle minutes, then exit | Holds. 128 of 256 MiB had arrived when the job ended, all of it when the keeper confirmed. Also with 1 GiB and 33 cuts |
| The keeper reports a refused write | Holds, for `mmap` and for a write whose program ended with 0 |
| No false errors while streams are cut | Holds with stored answers: 258 repeated calls in 74 cuts, no error. Controls: about 200 false errors when repeats run again. Unchanged, `nfs3_server` gives false errors too, since it forgets calls after 2,048 newer ones |
| The submitter killed during a large write | Holds. The job is gone 0.4 s after the port went dead. Before that, `docker kill` fails and the process stays |
| The agent restarted during a job | Holds: the job went on and all 3 GiB arrived. The size was checked, not the contents |
| The agent down while a job is killed and removed | Holds: gone 1.7 s after the agent knew which jobs exist, no process, mount or NFS client left |
| Driftwatch away for 75 s | Holds: 4 GiB arrived, every block right, no errors |
| The kernel closes a connection after 5 idle minutes | Holds: gone 5 min 15 s after the mount. 40 s or more later the job wrote the rest, and all 256 MiB arrived |

What was wrong or missing in the design, which is changed since:

1. **Writes to read-only files can be lost.** A program may create a file with mode 444 and write to it through the descriptor
   it has, as `git` does for its objects **[source: git 2.52, `object-file.c`]**. NFS has no open files, so once the
   library's descriptor cache has dropped the file, it opens it again by its path, and the operating system refuses. With
   400 such files open at once and a cache of 128, 272 were empty at the submitter. `bash` reported no error, only the keeper
   did. With mode 644, none were. The kernel's own NFS server lets a file's owner read and write it whatever its mode is, for
   this reason **[source: Linux 6.12, `fs/nfsd/vfs.c`, `nfsd_permission`]**.
   **Decided (2027-01-01):** the library does the same for files that the submitter owns. If only the mode is in the way, it adds
   the owner's read and write permission, opens the file and puts the mode back. With that, none of 400 files were lost
   with modes 444 and 000, also without any descriptor cache, and their modes were unchanged.
2. **`proxy_buffer_size 128k` alone stops nginx from starting**: `proxy_buffers` has to grow with it, for example to `4 128k`.
   So it is two lines.
3. **The kernel connects again at once**, not after 3 seconds. The longest stall with frequent cuts was 3.1 s. (This said that a
   connection younger than 3 seconds is the exception. It isn't: see "The worker's side".)
4. **`nfs3_server` needs more changes than two**: it grants every `ACCESS` request, reports 1 TiB of free space whatever there is,
   and sends `RMDIR` and `REMOVE` to the same function **[source]**.
5. **Hard links and FIFOs fail with "Unknown error 524"**, which programs don't know. The library should answer with `EPERM`.
6. **Stored answers need a limit.** "For the whole job" would grow without end. The prototype keeps the last 131,072.

### With four connections per mount (2027-01-01)

The same virtual machine, with `nconnect=4`. All **[measured]**.

| Claim | Result |
|---|---|
| No false errors while streams are cut | Holds with stored answers: 320 repeated calls in 308 cut streams (all four at once), 84 in 81 (single ones), no error. Control, repeats run again: errors in each of the 12 workers |
| The agent restarted during a job | Holds: all 3 GiB right, compared page by page |
| Writes can simply run again | **Didn't hold**, so the design changed. With a submitter that took 300 ms for one write in 32, about 50 writes of broken streams landed over newer data in 240 cuts. In two of four such runs the file ended with 1 MiB of old data, and the keeper confirmed it. None without the delay |
| With the answers of `WRITE` stored | Holds: no late write in 274 cuts with 77 repeated writes, where the first copy was still running, and none in 243 cuts with 63, where the repeat came first. Each byte was written once. The speed is the same: 1,421 and 1,440 MB/s, six runs each |

### On the real machines (2027-01-01)

Control machine: 4 Cortex-A72 cores without AES instructions, 4 GB, its usual services running. Worker: an i7-4790K. Gigabit
between them, 0.24 ms round trip. A second nginx with the real one's TLS settings, the submitter in a container on the control
machine, so its data passes nginx twice there. All **[measured]**.

The worker's agent network reaches the control machine's port 443 over the LAN, not over the tailnet: **holds**.

| | Default buffers | 128 KiB buffers | 128 KiB, `nconnect=4` |
|---|---|---|---|
| Write 1 GiB | 25 MB/s | 50 MB/s | 59 MB/s |
| Read 1 GiB | 21 MB/s | 39 MB/s | 38 MB/s, two files at once 57 MB/s in all |
| Control machine's CPU, write / read | 44% / 48% | 58% / 67% | 86% / 57%, two files 78% |
| nginx alone, of one core, write / read | 79% / 78% | 91% / 75% | 155% / 65%, two files 144% |
| Write 10,000 files of 4 KiB, one at a time | 259/s | 274/s | |
| Read them | 419/s | 397/s | |
| Delete them | 31 s | 32 s | |

- The control machine's own disk writes 229 MB/s, so it isn't the limit. The CPU is, mostly for encryption: gigabit's 110 MB/s
  isn't reached.
- The larger buffers double the speed of large files and do nothing for small ones. They are worth their two lines.
- Small files wait for round trips. Eight at a time, 4,000 files were written at 440/s and read at 1,756/s.
- `nconnect=4` lets nginx use more than one core. One file's reads don't gain, probably because the kernel reads too little ahead
  (not checked).
- The 1 GiB file written with four connections was right in every block. The other runs' files weren't compared.

One more finding, from the worker: **an agent that shares another container's network loses it when that container restarts**. It
keeps running and looks healthy, but nothing reaches it until it is restarted as well. For jobs this would also take away the
fixed address that running mounts depend on.

### The worker's side (phase 1, 2027-01-01)

The same kind of virtual machine, now with the product's agent, keeper, `docker-jobs` and file server. Small programs stand in for
Driftwatch and the submitter (`scripts/e2e/jobs/`). All **[measured]**.

| Claim | Result |
|---|---|
| Two mounts in one job, one of them read-only, and a scratch folder that the image has too | Holds: ids, modes and owners as under "Users", scratch empty with mode 1777, no capabilities, nothing left afterwards |
| Late `mmap` writes, and writes that a full disk refused | Holds: all 256 MiB arrived, and the full disk was `writesUnconfirmed` although the program ended with 0 |
| No false errors while streams are cut | Holds: none in 128 cut streams (all at once) and 25 (single ones). Control, repeats run again: errors in each of the 12 workers |
| A late write never replaces a newer one | Holds: in two runs with 128 and 125 cuts, each of the 1,000 writes ran once and in order. Control: 30 and 28 ran again, and 22 and 21 of those landed over newer data |
| 400 files with mode 444 or 000 open at once | Holds, all right |
| The submitter killed during a large write | Holds: the job waits, and is gone 0.4 s after the `DELETE` |
| The agent restarted during a job | Holds: all 3 GiB right, compared page by page |
| The agent down while a job is killed | Holds: gone 3.4 s after the agent knew which jobs exist, nothing left |

- **The kernel connects again at once, also if the broken connection was young.** It waited under 1 ms for connections that had lasted
  0.25 to 0.67 s, and no call took longer than 50 ms. The back-off of 3 seconds is set when the server closes, but closing the
  socket clears it again **[source: Linux 6.12, `xs_close`, `xs_connect`]**. It applies while the kernel still holds a socket, as after
  an attempt that failed.
- **Speed**, by turns with the prototype behind the same TLS, five runs each, medians. This isn't comparable with the 1,421 and
  1,440 MB/s above, which were measured without TLS.

| | Product | Prototype |
|---|---|---|
| Write 2 GiB | 1,064 MB/s (917 to 1,098) | 1,086 MB/s (1,010 to 1,112) |
| Write 2,000 files of 4 KiB, one at a time | 2,175/s (1,396 to 2,305) | 2,461/s (2,251 to 2,561) |
| Read them | 3,944/s (3,610 to 4,092) | 4,634/s (4,367 to 4,821) |

  Small files are 12 to 15% slower. The likely reason is that each call now runs on tokio's pool for blocking work, which lets apps with a
  single-threaded runtime use the library (not checked). Over a real network the round trip counts for far more.

### The control server's side (phase 1, 2027-01-01)

The same virtual machine, now with the real control server and the real library. In front of the control server is a small proxy that
takes TLS off and can cut streams, published on one address of the machine. All **[measured]**.

| Claim | Result |
|---|---|
| A whole job, set up through the API, with the LAN address found in Docker's list | Holds: two mounts, a variable, the log, the exit code, nothing left afterwards |
| No false errors while streams are cut, now with the control stream | Holds: none in 386 cut data streams (all at once) and 106 (single ones). No call took longer than 0.3 s and 1.3 s. Control, repeats run again: errors in each of the 12 workers |
| A late write never replaces a newer one | Holds: 263 cut streams, each of the 1,200 writes ran once and in order. Control: 27 ran again, and 20 of those landed over newer data |
| Late `mmap` writes, a full disk, 400 files with mode 444 or 000 | Hold, as before |
| The control server restarted during a job | Holds: all 3 GiB right, compared page by page |
| The agent restarted during a job, and down while a job is killed and cancelled | Holds: all 3 GiB right; gone 3.0 s after the agent was back |
| The submitter killed during a large write | Holds: the job waits, and is `lost` and gone after 122 s |
| The worker loses its power during a job | Holds: `machineLost` once it is back, nothing left. Docker shows the container as `exited` with code 255 |

- **An agent's request has to wait for a submitter that is away for a moment.** At first it got its `503` at once and tried again a second
  later. When the control stream broke together with the data streams, calls took up to 3.0 s, and with a cut every 400 ms a job hardly got
  on. Now the request waits up to its 10 seconds, and whoever connects again is asked for the stream again, since the last `open` may be lost.
- **Speed** with everything on one machine, three runs: 870 to 918 MB/s for writing 2 GiB, 1,479 to 1,529 files of 4 KiB written each
  second and 2,252 to 2,349 read, one at a time. Not comparable with the numbers above: the submitter has TLS now too, and the
  data passes a proxy twice.

### `dw` and nginx (phase 1, 2027-01-01)

The same kind of virtual machine, now with `dw run` as the submitter and a real nginx 1.31.11 in front (`http2 on`, `proxy_read_timeout 1h`,
`proxy_buffer_size 128k`, `proxy_buffers 4 128k`). Streams are cut between nginx and the control server. All **[measured]**.

| Claim | Result |
|---|---|
| A whole job through `dw run`, also with `dw` in a container | Holds: two mounts, a variable, the log, the container's exit code, nothing left afterwards |
| nginx reloaded 5 times during a job | Holds: no stream ended. The old worker processes kept theirs and were gone after the job. Slowest call 0.9 s |
| nginx restarted, and killed 3 times | Holds: no errors, every page right. Slowest call 1.1 and 1.6 s. A restart takes 10 s, since Docker waits that long for nginx to end |
| Driftwatch away for 30 and 75 s, with nginx answering 502 | Holds, with submitter and worker on two machines: the job waited, no errors, all 4 GiB right, and it was done 23 to 31 s after Driftwatch was back. On one machine it can get stuck: see "When something breaks" |
| No false errors while streams are cut | Holds: none in 411 cut streams (all at once) and 410 (single ones), slowest call 0.3 s. Control, repeats run again: errors in each of the 12 workers |
| A late write never replaces a newer one | Holds: 281 cut streams, each of the 1,200 writes ran once and in order. Control: 39 ran again, and 24 of those landed over newer data |
| Each log line comes once and in order while streams are cut | Holds: 40,000 lines each on stdout and stderr, 8 and 21 cuts in two runs |
| The control server restarted, the agent restarted, and the agent down while a job is killed and cancelled | Holds: all 3 GiB right each time; gone 3.1 s after the agent was back |
| The submitter killed, the worker without power, late `mmap` writes, a full disk, 400 files with mode 444 or 000 | Hold, as before |

- **Log lines could get lost after a break**, when one had the same time as the last line before it, or an earlier one. Found by a unit test, and
  fixed as under "The library".
- **The end of a log could get lost**: the library was asked to sync before the last lines had been sent, and the container went right after its answer.
- **Speed**, three runs with everything on one machine: 622 to 764 MB/s for writing 2 GiB, 1,198 to 1,359 files of 4 KiB written each second and
  1,895 to 2,015 read, one at a time. That is less than with the small proxy above, since nginx takes TLS off and the data passes it twice. Other virtual
  machines were running, but idle.

### The web UI (phase 1, 2027-01-01)

The same kind of virtual machine and nginx. `ui.mjs` clicks through every dialog in Chrome with real mouse and keyboard events, and asks the
API what each click did. All **[measured]**.

| Claim | Result |
|---|---|
| While a job runs, its two containers are nowhere in the machine list, usage and sizes | Holds, for the worker and for Driftwatch's own machine, which is the same Docker here. The others on it are listed |
| Status, update and log rules and MCP leave them out, and the submitter gets its log | Holds, in `cargo test` with the real agent, rules and MCP tools on a fake Docker. Control, without the filter: it fails |
| Keys: make, rename, other machines, revoke. The switch, and the LAN address by hand and looked up | Hold. Revoking the key of a running job ended it with `keyRevoked`, and nothing was left |
| A released agent from before jobs | Holds: its containers are listed, and the dialog says that it is too old |

- **The list couldn't tell keys apart**: it showed their last four characters, which are the addresses and not the secret. Found in the first
  screenshot with two keys. Now it shows how they start.

### Setting it up (phase 1, 2027-01-01)

The same kind of virtual machine, with the real image, and Tailscale's container on a tailnet of its own (Headscale 0.29.9). One setup with
`userns-remap` and a proxy for Docker's socket, one from `deploy/worker` without them. All **[measured]**.

| Claim | Result |
|---|---|
| Tailscale passes on port 7443 to the agent's fixed address, and nothing else | Holds: 7443 is open, the ports for files aren't. The agent stays reachable when the Tailscale container restarts |
| A job reaches the internet, but not the LAN, the worker or the agent | Holds, also after the worker restarted: the rules were loaded 2.6 s before Docker started. Control, without them: the proxy, the router and the worker's SSH answer. Other containers don't, Docker keeps its networks apart |
| An agent from before jobs is replaced by a new one with jobs, and back | Holds, back with `tailscale serve reset` |
| The release before jobs opens a database that has jobs in it, and then this one again | Holds |
| Docker restarted or upgraded during a job | The container and its writes go on, every file right. An upgrade needed a fix, below |
| Memory, 4 GiB written and read | `docker-jobs` 10 MB, the agent 44 MB, Tailscale 52 MB, the control server 49 MB |

- **After an upgrade of Docker, a job's end was never noticed**: `docker-jobs` kept the old socket, and `dw` waited for a job that was over. Fixed
  as under "When something breaks".
- **The example for nginx didn't pass on upgrades**, so no job could start behind it. Fixed, and a job ran through it.

### The first jobs on real machines (phase 1, 2027-01-01)

The machines of "On the real machines", now with the released image, the real nginx with 128 KiB buffers, and `dw` on a desktop on the same LAN,
with its folder in memory. So the submitter's own encryption isn't on the control machine, unlike in the prototype. One run each, all **[measured]**.

| | Result |
|---|---|
| Ids, owner, log, stderr, exit code | Right |
| The firewall | The internet and DNS work. The router, the control machine's port 443, the worker's SSH, the agent and a tailnet address are refused. The desktop reaches the first three |
| Write 1 GiB, with `fsync` | 48 MB/s, every byte right |
| Read 1 GiB, in a new job | 43 MB/s, right |
| 1,000 files of 4 KiB, one at a time | 363/s written, 338/s read, all right |
| Another site behind the same nginx meanwhile | 14 ms instead of 12 (median), slowest 24 ms |
| Another program on the worker that writes to its disk meanwhile | As fast as without the transfer: 454 MB/s, the slowest 16 MiB in 54 ms instead of 59 |
| Cancelled with Ctrl-C while it wrote | Exit code 130, and gone after 1.9 s. No container, volume, NFS mount or client left |

That other programs aren't slowed down holds while the files can be reached. The slow case under "When something breaks" wasn't tried here.

### Stored logs and the web UI's routes (phase 2, 2027-01-01)

The same kind of virtual machine and nginx, with `dw run` (`t11.sh`, `t10.sh`). All **[measured]**.

| Claim | Result |
|---|---|
| 120,000 lines on stdout and stderr, one of them 40,000 characters long | The stored 1 MiB is the end of what `dw` got, on both streams, and is marked as cut |
| Cancelled in the web UI while it writes as fast as it can, over a million lines | Gone after 1.7 s. 33,825 lines are stored, without a gap |
| Driftwatch killed, or the agent, and back after the container has ended | The whole log is stored |
| The worker loses its power | The log from before is stored once the machine is back |
| A job that only says something | 0.5 s from `dw run` to its end |
| The tests from before with a whole job, cut streams, restarts of either side, and a killed submitter | Hold, as before |

- **Missing lines could go unnoticed**: if Docker refused to give a log, or the container was gone when Driftwatch connected again, the
  submitter's log counted as complete. Found by the test for `logIncomplete`, and fixed.

### The Jobs page (phase 2, 2027-01-01)

The same kind of virtual machine and nginx. `ui.mjs` clicks through the page in Chrome, with jobs in every state. All **[measured]**.

| Claim | Result |
|---|---|
| No jobs at all, then 4 that wait or run and 63 that have ended, in two pages | Shown, each with its state, and with why it waits or failed. No arguments in the answers or on the page |
| A hidden tab | Asks for nothing, and at once when it is visible again |
| A job's page that is open while the job waits, starts, prints and ends | Follows without a reload: its two lines, that the container has ended, and that the job is over |
| A stored log of 37,449 lines whose start is cut off | All lines are there, with the notice before the first one |
| An end that is missing, a log that had to make room, a machine that was away, a job that never started or printed nothing | Each says so |
| Cancelling a job that waits, and one that runs | Asks first. "Keep it" and Escape change nothing |
| The logs of containers and of a compose project in the same viewer | As in the version before, by the same test |
| A phone, light and dark | No sideways scrolling |

- **A job could wait without a reason**: one that was submitted to a machine that was known to be unreachable wasn't told, and neither was `dw`.
  And the reason stayed once the machine was back and another job ran first. Found while reading the code for this page, and fixed.

### Limits (phase 2, 2027-01-01)

The same kind of virtual machine, with 6 CPUs and 5.8 GB (`t12.sh`, `ui.mjs`). All **[measured]**.

| Claim | Result |
|---|---|
| No limits, and limits of 99 CPUs and 1 TB | Docker gets the same both times: 6 CPUs, 80% of the memory |
| 1.5 CPUs, 512 MB and 12 seconds, and a job that asks for nothing | Docker and the container's cgroup have exactly these, and the Jobs page shows them |
| The limit for the run time is removed during the job, and Driftwatch and the agent restart | It still ends after 12 seconds |
| `dw run` with 1.6 CPUs, 513 MB or 13 seconds | Refused, with the limit in the message. At the limit it runs |
| The fields in both dialogs, in Chrome | Saved and shown again. The switch keeps them, also what is only typed. What isn't a number is refused |

### Turning machines on (phase 2, 2027-01-01)

Two of these virtual machines: one with Driftwatch and `dw`, and the worker. A stand-in button switches the worker as a mainboard would, so a press
while it runs shuts it down (`power.sh`). All **[measured]**.

| Claim | Result |
|---|---|
| Turned off in the web UI, then a job is submitted. Driftwatch restarts while the machine starts | Pressed once, about 50 s after the shutdown began. The job ends well |
| Only the agent is stopped | Nothing is pressed. The job starts when the agent is back |
| The machine shuts down by itself, then a job is submitted | Pressed once, 632 s after that. The job ends well |
| The switch in the dialog, and the Jobs page while the machine shuts down and starts, in Chrome | Works, and says what the job waits for |

The other rules are tested with a fake button, which counts presses: a restart at each point, a press without an answer, a start that fails, two jobs
for one machine, and a job that is cancelled, lost or out of time while the machine starts.

### Turning machines off (phase 2, 2027-01-01)

The same two virtual machines and the stand-in button (`power.sh after`, `ui.mjs`). All **[measured]**.

| Claim | Result |
|---|---|
| A job turns the machine on and ends well. Driftwatch restarts a minute later | It says at once again when the machine is turned off, and presses once, 601 s after the restart |
| Another job is submitted while the machine shuts down | It waits, and says so. The machine is turned on again 56 s after the press, and the job ends well. Four presses in all |
| The switch in the dialog, and what the Jobs page, the machine's page and the dialog say, in Chrome | The time, the same everywhere. Nothing while a job runs |
| Somebody shuts the machine down in the web UI during the 10 minutes | It isn't Driftwatch's to turn off any more |
| Turning on as before (`off`, `agent`, `away`) | No change: 2, 0 and 1 presses |

The other rules are tested with the fake button, which counts presses: a login that is stored already or only in the host data, host data that can't be read, a
collector that has stopped, a machine that somebody else started, a job that never ran, a press in the UI before and at the same time, a press without an
answer, a button that refuses the login, and a restart at each point.

### The Test button (phase 2, 2027-01-01)

In the virtual machine, with everything on one computer, so the speeds only say that the test measures the right thing (`t13.sh`, `ui.mjs`). All **[measured]**.

| Claim | Result |
|---|---|
| Its numbers are those of a job | Five tests: 620 to 700 MB/s read, 620 to 730 written, 1,200 to 1,700 small files read each second, 1,900 to 2,200 written. A job through `dw` right after them wrote 1 GiB with 500 MB/s, and 1,300 small files each second. It takes 2 s |
| Driftwatch and the worker in two virtual machines | 90 to 117 MB/s read and 136 written, 780 small files read each second and 1,200 written |
| A file that the worker never had isn't read from its cache | 32 MiB arrive in 32 reads. Control: the second time there are none, at 18 GB/s. `O_DIRECT` avoids the cache too, and isn't needed. Reading back what was just written came from the cache in 1 of 3 |
| Files in `/dev/shm` of a read-only container | Work. Docker gives it 64 MB. If it is too small or missing, the test says so. Since phase 3 the files are in Driftwatch's own memory |
| Driftwatch, and then the agent, killed at ten moments during a test | Nothing left on the worker, in the database or in memory. The next test works |
| A job beside a test | One that comes meanwhile waits, then ends well. While a job runs, the test is refused |
| The machine can't reach the LAN address; a reverse proxy without `Upgrade`; a port that refuses the mount | Each fails with its own part, and leaves nothing |
| An agent, and then a `docker-jobs`, from before the button | The button is off and says so. Jobs still run |
| The dialog in Chrome, also on a phone | Works, and shows the same numbers as the API |

Found on the way:

- **A job whose mount hangs could stay for 2 minutes after it was cancelled.** While Docker mounts something for a container, it doesn't answer about that container, so the agent
  couldn't say how it is, and Driftwatch asked that before it had the job removed. Now the `DELETE` comes first: the port goes dead, and the mount ends at once.
- **Docker's error for a mount that failed has the export path in it**, which is a secret of the job. Only the reason is passed on now.

### The image's own user (phase 2, 2027-01-01)

Two virtual machines, one with `userns-remap` and one without, and `dw run` as uid 1000 (`t14.sh`). All **[measured]**.

| Claim | Result |
|---|---|
| Images with a number, a name, no user, and `nobody` | Each reads files that only the submitter may read, and writes, renames and deletes. All of it belongs to the submitter afterwards |
| What the job sees | Its own uid and gid as the owner. `chown` to itself works, to anybody else it doesn't |
| Another user of the container, `nobody`, or another user of the worker, inside the job's mount | Refused. Control: the job's own user can read there |
| The mounted folder's owner, as the job's very first question | Container root. Right 6 seconds later, and at once if something inside was opened |
| A process of container root switches to another user | Refused |
| A uid or gid of 70000 | With a shift, refused with the reason, for the submitter and for an image, by number and by name. Without one it works |

### Phase 2 on real machines (2027-01-01)

The machines of "The first jobs on real machines", with the released image, a real power button, and `dw` on a desktop on the same LAN. The worker has
`userns-remap`. One run each, all **[measured]**.

| | Result |
|---|---|
| The Test button. Driftwatch is the submitter here, on the small ARM board | 62 MB/s read, 104 written. 452 small files read each second, 507 written. The control link answers in 45 ms. Nothing left afterwards |
| A job as the submitter, and one as the image's user (container root without capabilities) | Both read a file that only the submitter may read. New files belong to the submitter |
| The worker is turned off in the web UI, and 33 s later a job is submitted | Pressed once, 51 s after the press that turned it off. The worker is there 30 s later, and the job ends well within a second |
| Nothing else is submitted, and nobody logs in | Pressed once, 601 s after the job ended. 8 s later the worker is away, and it stays off |

Not tried there: images with a user other than root, limits, and failures while a machine starts or stops. Those were tested in virtual machines or with the fake button.

### A restart during a mount (phase 3, 2027-01-01)

A virtual machine with `userns-remap`. The submitter is stopped (`SIGSTOP`) right before Docker mounts the job's files, so the mount hangs. Then Driftwatch restarts, and
the submitter goes on (`t4.sh mount`). One run each, all **[measured]**.

| Driftwatch, agent | Result |
|---|---|
| Driftwatch from before, a new agent (nothing changed in it) | `failed`, `mountFailed` after 2 minutes, when `docker-jobs` gives up the mount |
| The new Driftwatch, and an agent from before or a new one | The job goes on, and ends well 33 s after the restart |

There were two mistakes, both in Driftwatch:

- **It gave up too early.** It asked the agent for its jobs before it sent the new tokens, and waited 30 seconds, as long as the agent waits for Docker. So the agent's answer came too late each time,
  the tokens were never sent, and the mount never got a stream. Now Driftwatch waits 45 seconds, also for the answer to the tokens.
- **The first stream had the wrong ids.** The agent opens streams as soon as it has the token, before it has answered. Until that answer, Driftwatch told the submitter that ids aren't shifted,
  and the library keeps what the first stream says. So the job was refused its own files. Now the shift comes from the agent's first answer.

With a fake Docker, each correction alone still fails: no stream without the first, and a refused mount without the second.

Most of the 33 seconds were the agent waiting for Docker. Since the next step it waits 10 seconds there instead of 30, see below.

### Logins for private registries (phase 3, 2027-01-01)

Virtual machines with a private registry (`registry:3.1.5` behind nginx, which wants a made-up login) and the real Docker (`t15.sh`). One with `userns-remap` and the older image store, one
without it and with containerd's. One run each, all **[measured]**.

| | Result |
|---|---|
| A key with the login, in both image stores | The image is pulled, and the job ends well |
| A key without it, before and after the image is on the worker | `notAllowed`, before the agent gets the job |
| An agent or a `docker-jobs` from before | Jobs with a login fail with `machineNotAccepting`, and the login is never sent. Other jobs run |
| A Driftwatch from before, with the database of the new one | A key with a login is refused, and one without works |
| A restart during a mount (`t4.sh mount`), with an agent from before and the new one | The job goes on and ends well, 32 s and 13 s after the restart |

With a fake Docker, where its requests can be read: the login is in the header of the pull, and in no other request, table, log, error or answer.

A mistake from before was found on the way: if the database failed just as a job was given to the agent, the job kept its place, never started and never ended. Now it is given back.

### Files in memory and encrypted data (phase 3, 2027-01-01)

A virtual machine with the submitter, Driftwatch and the worker (`t16.sh`). The input is 64 MiB that the submitter has only encrypted (AES-256-GCM in blocks of 64 KiB). Each 4 KiB of the plain text has the same
32 random bytes in it, which can be searched for. The results go to a folder in memory. All **[measured]**.

| | Result |
|---|---|
| A job reads the encrypted input and writes its inverse, 12 times, while a proxy cuts the data streams 391 times | `done`, and the results are right |
| The whole disk of the virtual machine (24 GB) is searched for these bytes afterwards, and for their inverse | The input 0 times, the results 0 times. Control: with the results in a folder on the disk, 16,388 times |
| Results that are larger than their folder in memory | The program gets "No space left on device". It ends with 0 all the same, and the job is `failed` with `writesUnconfirmed`. What was stored stays below the limit |
| A read function that fails from the middle of its file on | "Input/output error" for that file. The rest of the job works, and it ends as its program does |
| A read function that never returns | The other files go on at once. The program that reads it gets its error after 120 s, twice the library's limit: probably the kernel asks again after the first error **[verify]** |
| The same job is cancelled while it waits for that function | Over after about 1 s |

The Test button, ten tests each, in the same virtual machine. Averages:

| | Files in `/dev/shm` | Files in Driftwatch's memory |
|---|---|---|
| Read, written | 740, 770 MB/s | 720, 790 MB/s |
| Small files read, written each second | 1,670, 2,250 | 1,910, 2,700 |
| Memory of Driftwatch's container: before, at most, after ten tests | 3, 56, 13 MB | 3, 56, 13 MB |

The speed for large files differs by up to 40% from one test to the next, so those are the same. Small files are faster, since nothing is opened or synced.

Found on the way:

- **Freed memory stayed with Driftwatch.** Without `malloc_trim`, it had 118 MB after ten tests and 191 MB after 24, nearly all of it free: each test had left its files' memory in the heap of another thread.
  With it, 10 MB after 12 tests.
- **A file with a read function takes more memory than an empty one**, about 5.2 MB for what was counted as 4 MB. It counts 2 KiB now. A test measures what a `Memory` really takes.
- **If every stream of a job is cut each 150 ms, also its control stream, it doesn't get anywhere.** That is the same with folders on a disk, and nothing new. With a cut each 400 ms it does.

### Recommendation

**Go on to phase 1, with these changes to the design**, which are made above. Apart from the read-only files, every
claim about correctness held, also under failures, and no result needs a different architecture.

1. The library reads and writes the submitter's own files whatever their mode is (decided).
2. A fork of `nfs3_server`: any byte stream, stored answers with a limit, real `ACCESS` and free space, `RMDIR` apart from
   `REMOVE`, `EPERM` for hard links.
3. 128 KiB buffers in nginx, as two lines.
4. Four connections per mount instead of one. Stored answers were tested with one connection only, so the test with cut streams
   has to run again with four.
5. The agent gets a network of its own instead of another container's.

**What to expect:** 40 to 60 MB/s through a small ARM board, with most of its CPU in use while data flows. That suits jobs that
compute a lot per byte, such as video. It doesn't suit jobs that mainly copy data or open many small files, which should use
scratch space. If that is too slow, a Unix socket for apps on the control machine is the next step, since it saves one of the
passes through nginx.

**Nomad with an NFS share** would probably move data faster, since nothing is encrypted twice (not measured). It would need a central
file server and list of paths, which requirement 1 rules out.

## Messages and defaults

Control stream, one JSON object per line with a `type`. Unknown fields and types are ignored.

| From | `type` | Fields |
|---|---|---|
| Submitter | `submit` | `version`, `machine`, `image`, `args`, `envNames`, `workdir`, `user`, `mounts` (`target`, `readOnly`), `scratch`, `network`, `cpus`, `memoryMb`, `startWithin`, `timeout` |
| | `resume` | `version`, `job`, `logsAfter` (only log lines with a later time are sent again) |
| | `env` | `variables`, with their values, when asked |
| | `synced` | The library has synced its files (step 3 of the end). `error` if it couldn't |
| | `cancel`, `ping` | |
| Driftwatch | `accepted` | `job`, `token` (for `resume` and data streams) |
| | `state` | `state`, `detail` |
| | `open` | `conn`, `idShift`, `exportPath` |
| | `log` | `stream`, `at`, `text` |
| | `sendEnv` | The job is about to start: please send `env`. Asked even if there are no variables: a submitter that never got `accepted` can't answer, and has submitted the job again |
| | `sync` | Please sync, then send `synced` |
| | `exit` | `state`, `code`, `reason`, `message`, and `logIncomplete` if the end of the log may be missing |
| | `ping` | |

`user` is `{"ids": {"uid": …, "gid": …}}` or `"image"`, and times are in seconds. A submitter also ignores states and reasons that it
doesn't know. In `submit`, a value that Driftwatch doesn't know is a `badRequest`: an unknown `network` must not become the internet.

Reasons: `badRequest`, `notAllowed`, `machineNotAccepting`, `machineDidNotStart`, `startTimeout`, `imageNotFound`,
`imageArchitecture`, `lanUnreachable`, `mountFailed`, `containerFailed`, `timeout`, `writesUnconfirmed`, `submitterAway`,
`machineLost`, `keyRevoked`, `internal`.

### The agent's routes

`GET` and `PUT /v1/jobs` answer after the agent has asked Docker, or after 10 seconds if Docker says nothing, as while a mount hangs (30 before 2027-01-01). Driftwatch waits 45 seconds
for them. `PUT` has taken effect before its answer: streams with the new token can come first.

A job's id is 16 to 64 lowercase letters and digits. A failure is `{"reason": …, "message": …}`. The agent and `docker-jobs`
refuse unknown fields in what they are sent, so a new field has to be left out while it has its default.

| Request | Body, answer |
|---|---|
| `GET /v1/jobs` | `ready`, `problem` (why not), `holding`, `idShift`, `ports` (`first`, `count`), `arch`, `cpus`, `memoryMb`, `tests` (it and `docker-jobs` know `test`), `logins` (they know `login`), `jobs` (each with `id`, `port` and the fields of an event) |
| `PUT /v1/jobs` | `{"jobs": {"<id>": {"port", "timeout", "data"}}}`: every job that exists on this machine. The agent goes on with these from what Docker has, takes the new `data` for those it runs already, and removes all others. Needed while `holding` is true. Answers like `GET` |
| `POST /v1/jobs/{id}` | `image`, `args`, `env` (with values), `workdir`, `user`, `mounts`, `scratch`, `network`, `cpus`, `memoryMb`, `timeout`, `port`, `exportPath`, `data`, and `test` for the Test button: the image is then the agent's own, and there is one mount at `/files` and no `args`. `login` only if the image needs one: `scope` (such as `ghcr.io/example`), `username`, `password`. 202, and the rest comes as events. 409 while `holding`, or if the id or port is taken |
| `GET /v1/jobs/{id}/events` | NDJSON. Each line is the whole state, the first one at once: `phase`, `detail`, `imageId`, `startedAt` (Unix microseconds), `exitCode`, `oomKilled`, `reason`, `message`. In between, `{"type": "ping"}` every 15 s. 410 for a job that the agent doesn't have |
| `GET /v1/jobs/ping` | 204 at once, to measure the response time |
| `DELETE /v1/jobs/{id}` | Port dead, containers killed and removed, then the volumes. 204 when all of it is gone, also if there was nothing. 409 while `holding` |

- `data` is where the job's streams go: `address` (an IP address and port), `serverName`, `ca` (PEM, left out for a public one),
  `token`.
- `exportPath` is `/` and 22 to 64 letters, digits, `-` or `_`. The control server makes it up.
- `phase` is `preparing`, `running`, `finishing`, `ended` or `removing`. `ended` without a `reason` means that the container ended by
  itself and all writes arrived, whatever its `exitCode` is.

### The web UI's routes

Signed in, as for all of the web UI's API:

| Request | Body, answer |
|---|---|
| `GET /api/jobs/keys` | `keys` (each with `id`, `name`, `hint`, `permissions`, `createdAt`, `expiresAt`, `lastUsedAt`, `expired`, `jobs`), `maxKeys`, `maxDays`, `defaultOpen`, `maxOpen`. `hint` is how the key starts: all keys end alike, with the addresses. `jobs` is how many of its jobs wait or run |
| `POST /api/jobs/keys` | `name`, `expiresAt` (Unix seconds), `permissions` (`machines`: a list, or `null` for all; `limits` and `maxOpen`, left out if there are none and if it is 20; `logins`, a list of ids, left out if it is empty). Answers `id`, `token` (only now), `lan`, and `lanProblem` if the key has no LAN address |
| `PATCH`, `DELETE /api/jobs/keys/{id}` | `name` and `permissions`; revokes the key |
| `GET /api/jobs/logins` | `logins` (each with `id`, `scope`, `createdAt`, `changedAt`, and `keys`: how many may use it), `maxLogins`. Never what is in them |
| `POST /api/jobs/logins` | `scope`, `username`, `password`. Answers `id` and `scope` as it is stored. 409 if there is one for that path |
| `PUT`, `DELETE /api/jobs/logins/{id}` | `username` and `password`, for the same path; deletes it, also from every key |
| `GET /api/machines/{id}/jobs` | `accepts`, `power` (it has power control), `turnOn`, `turnOff`, `hostData` (it says who logs in), `limits` (`cpus`, `memoryMb`, `timeout` in seconds, each only if there is one), `worker` (`arch`, `cpus`, `memoryMb`, `tests`: it is new enough for a test), `problem` (why it can't run jobs) |
| `POST /api/machines/{id}/jobs/test` | Begins a test. 202, or 409 with the reason |
| `GET /api/machines/{id}/jobs/test` | The last test since Driftwatch started, or `null`: `startedAt`, `running` (something of it is left), `decided`, `lan`, `response` (microseconds), `read` and `write` (bytes each second), `smallRead` and `smallWrite` (files each second), each `null` until it is known, and `failed` with its `part` (`driftwatch`, `machine`, `lan`, `mount`, `read`, `write`, `smallFiles`) and `message` |
| `PUT /api/machines/{id}/jobs` | `accepts`, `turnOn` and `turnOff` (400 without power control), `limits`: what is left out stays. `limits` replaces all three. `GET /api/agents` has `accepts` too, as `acceptsJobs` |
| `GET /api/jobs/lan` | `set` (by hand), `address` (what is used), `problem`. It checks now |
| `PUT /api/jobs/lan` | `address`, or `null` to look for it in Docker's list. 409 if Driftwatch doesn't reach itself there |
| `GET /api/jobs` | `open`: all that wait or run, oldest first. `ended`: a page of those that ended in the last 30 days, newest first. `next`: for `?before=` of the next page, whose `open` is `null`. `?limit=` is 50, at most 200 |
| `GET /api/jobs/turn-off` | The machines without a job that have the switch for it: `machine`, `at` (Unix seconds: it is turned off then) or `staysOn` (why not), and `ours` (a job turned it on) |
| `GET /api/jobs/{id}` | One job, as it is in the list |
| `GET /api/jobs/{id}/log` | Server-sent events as from `GET /api/logs`, with the job's id as `c`. See below |
| `POST /api/jobs/{id}/cancel` | Answers at once. 409 if the job has ended already, or is about to for another reason |

A job in the list has `id`, `keyName`, `machine`, `image`, `imageId`, `state`, `detail` (such as what is wrong with the machine it waits for), `ahead` (while it waits:
how many jobs its machine finishes before it), `submitterAway`, `outcome` (`state`, `code`, `reason`,
`message`), `ending` (`outcome` is decided, and the job is being removed), `createdAt`, `startedAt`, `endedAt`, `removed` (nothing is left on
its machine), `mounts`, `scratch`, `network`, `cpus`, `memoryMb`, `startWithin`, `timeout`, and `log`: `bytes`, `startCut`, `endMissing` and
`dropped` (it had to make room), or `null` if none is stored. `cpus`, `memoryMb` and `timeout` are what the job got. Before its start they are what it
asked for, or `null`. It never has the arguments, which can hold secrets.

`state` is `startingMachine` for the first job that waits for a machine that is starting. That is only shown: in the database such a job is `queued`,
since every other state means that the agent may have it.

The log of a job that isn't over comes from the worker, from its last `tail` lines (500) or from `since` on. Before the container starts,
the stream waits. Its event `end` comes once the job is over, so from then on the stored log can be had from the same address. That one is
sent whole, with a state `startCut` before its first line or `endMissing` after its last one if that is so, or only `noLog`, with the reason.

### The routes of `docker-jobs`

On its Unix socket, for the agent only:

| Request | Body, answer |
|---|---|
| `GET /jobs` | `ready`, `problem`, `address`, `ports`, `arch`, `cpus`, `memoryMb`, `remapped` (Docker shifts ids), `tests` (it knows `test`), `logins` (it knows `login`), `jobs` (`id`, and `container` and `keeper` with `state`, `exitCode`, `oomKilled`, `startedAt`, `finishedAt`) |
| `POST /images/pull` | `image`, and `login` as above if there is one. Answers `imageId` and `note` |
| `PUT /jobs/{id}` | As `POST /v1/jobs/{id}`, without `timeout` and `data`, with `imageId`. Makes the volumes, the keeper and the container. 409 if something with the job's names exists |
| `POST /jobs/{id}/start` | |
| `GET /jobs/{id}/wait` | Answers when the container has ended |
| `POST /jobs/{id}/sync` | `confirmed` and `message`: the keeper's result |
| `POST /jobs/{id}/kill`, `DELETE /jobs/{id}` | |

### Defaults

| Default | Value |
|---|---|
| `timeout` | 24 hours, or the limit if that is lower |
| `startWithin` | 1 hour |
| Turn on for jobs, turn off afterwards | Off |
| A machine that is away before a job turns it on, and that starts | 10 minutes each |
| A machine without a job before it is turned off | 10 minutes |
| CPU, memory | All cores and 80% of the machine's memory, or the limit if that is lower |
| Pids | 4,096 |
| Jobs at once on a machine | 1, the oldest first |
| Jobs that wait or run | At most 20 for each key, which can be changed, and 200 in total |
| A control stream without an answer | 45 seconds |
| The agent's answer about its jobs | 45 seconds: it waits 10 for Docker itself, and 30 before 2027-01-01 |
| Registry logins | At most 50 |
| Stored logs | The last 1 MiB of each job, 30 days, 100 MiB in total |
| Ports of an agent | 16, from 20490 |
| A test | 3 minutes at most, 45 seconds until the first stream arrives |
| Network | Internet |
| User | The submitter's uid and gid. If that is root, the job is container root, without capabilities |
| Mounts, scratch folders | At most 32 each |
| A read function of the app | 60 seconds for each read, 4 at once for each file, 32 for each job |

The worker's settings, the same for the agent and `docker-jobs`: `DRIFTWATCH_JOBS_DOCKER` (the socket of `docker-jobs`),
`DRIFTWATCH_JOBS_ADDRESS` (the agent's fixed address) and `DRIFTWATCH_JOBS_PORTS` (`20490-20505`).

## Open questions

- **Old images** pile up on the worker.
