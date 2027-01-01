# driftwatch-nfs

The NFSv3 server in Driftwatch's job client. It is a fork of [`nfs3_server`](https://github.com/Vaiz/nfs3) 0.12.1 by
Vaiz, which started as a fork of [`nfsserve`](https://github.com/xetdata/nfsserve) by XetData. The licence is theirs,
BSD-3-Clause ([LICENSE](LICENSE)). The message types come from `nfs3_types`, unchanged.

It isn't meant for use outside this repository: it has no listener, and a file system has to implement
`vfs::NfsFileSystem`. Why each change is needed is in [docs/JOBS.md](../../docs/JOBS.md).

## Changes

Added:

- `server.rs`: serves any byte stream. Upstream only has a TCP listener.
- `answers.rs`: stores the answers of calls that change something, and sends them again when a call is repeated. Upstream
  drops a repeated call without an answer, and forgets calls after 2,048 newer ones.
- Several exports in one server, each writable or not (`mount`, `check_writable`).
- `ACCESS` asks the file system. Upstream grants everything.
- `Server::finish` waits for the calls that still run after their streams have ended.
- `read_waits`: reads that wait for a function of the app run beside the others, and take no place from them.
- `FSSTAT` reports the real free space. Upstream reports 1 TiB.
- `RMDIR` apart from `REMOVE`, and `CREATE` tells the file system whether the name must be free (`GUARDED`).

Changed:

- Hard links and device files are refused with `EPERM` instead of `NOTSUPP`, which programs see as "Unknown error 524".
- Calls run on the blocking pool, so a file system may make ordinary system calls.
- `READDIR` goes on after the folder has changed, as `READDIRPLUS` does upstream.
- Files may be larger than 128 GiB.
- `EXPORT` names no export, and neither paths, names of files nor credentials are logged. Failed calls are logged as `debug`.

Removed: the TCP listener, the portmapper, the transaction tracker, the read-only adapter, the in-memory and mirror file
systems, and upstream's table of pedantic lints.
