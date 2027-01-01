# Jobs in a virtual machine

The unit tests have no kernel that mounts anything. These do: Debian 13 with rootful Docker and `userns-remap`, in QEMU inside a
rootless container, so nothing has to be installed here. The control server, the agent, `docker-jobs`, the keeper and the submitter
(`dw run`) are the product's, and everything is set up through the web UI's API (only the session comes straight from the database). In
front is nginx with the settings of a real one (`nginx.conf`). Its port is published on the guest's own address, so Driftwatch has to find
its LAN address by itself. Two programs of `crates/driftwatch-lab` help: `front` cuts streams between nginx and the control server, and `submit`
is the submitter for the controls, since `dw` has no switch that breaks it.

```sh
AWS_LC_SYS_USE_SYSTEM=0 cargo build --release -p driftwatch -p driftwatch-lab -p driftwatch-cli
scripts/e2e/jobs/vm.sh up                       # about 440 MB the first time; its files are in target/e2e/jobs-vm
scripts/e2e/jobs/vm.sh ssh 'ls /root/ready'     # exists after a few minutes, when Docker is installed
scripts/e2e/jobs/push.sh bin                    # without `bin`: the scripts only
scripts/e2e/jobs/vm.sh ssh 'bash /root/t1.sh'
scripts/e2e/jobs/vm.sh down
```

With `REMAP=no` in front of `vm.sh up`, Docker in the VM doesn't shift the ids of containers (`userns-remap`). With `VM=b` in front of `vm.sh` and `push.sh` it is another VM, so that tests can run at the same time. In one VM: one test at a time, since they share the names of their containers.

| Test | What it shows |
|---|---|
| `t1.sh` | A whole job: ids, two mounts of which one is read-only, a variable, a scratch folder that the image has too. Then one from inside a container |
| `t2.sh` | Late `mmap` writes arrive before the job ends, and writes that a full disk refused are reported |
| `t3.sh 30 600` | No false errors while streams are cut. Control: `t3.sh 30 600 answers=0` has to show some |
| `t4.sh submitter`, `t4.sh control`, `t4.sh agent`, `t4.sh mount` | The submitter is killed, and its job is lost after 2 minutes; the control server restarts during a job; the agent does, and is down while a job is killed and cancelled; the control server restarts while a job's mount hangs. Control for the last one: `OLD_CONTROL=<program in the guest> t4.sh mount` with a build of d1560ed has to fail. With `OLD_AGENT` instead it has to pass |
| `t5.sh 40000 300` | Every log line comes once and in order while streams are cut |
| `t7.sh reload`, `t7.sh restart`, `t7.sh kill` | nginx reloads 5 times, restarts as `docker restart` does, and is killed 3 times during a job |
| `t8.sh 444`, `t8.sh 000` | More read-only files open at once than the library keeps descriptors |
| `t9.sh 4 300 400` | A late write never replaces a newer one. Control: `answers=0` has to find some that did |
| `t10.sh crash`, then `t10.sh check` | The worker loses its power during a job, and its log is stored afterwards. The guest needs a few seconds in between |
| `t11.sh` | The stored log is the end of what the submitter got: too long, cancelled while it writes, with Driftwatch or the agent away at the end. `long`, `cancel`, `away` and `short` are its parts |
| `t12.sh` | Limits of the machine: what Docker and the job's cgroup got, also with limits above what the machine has; the run time stays when Driftwatch and the agent restart; more than a limit is refused |
| `t13.sh speed`, `job`, `control`, `agent`, `broken`, `old` | The Test button: its numbers beside those of a job; a job that comes meanwhile; either side killed at ten moments; a container without `/dev/shm`, a proxy without `Upgrade`, a LAN address and a mount that don't work; an agent or `docker-jobs` from before it, which has to be put at `/usr/local/bin/driftwatch-untested` (a build of e3f72e9) |
| `t14.sh` | Jobs as the image's own user: a number, a name, none and `nobody`; whose the files are, who else is refused them, and ids that don't exist in containers. It should also run in a VM without `userns-remap` |
| `t15.sh`, `t15.sh old` | Private images from a registry in the guest that wants a login, with made-up credentials: with and without the login, a wrong one, one that is replaced and deleted, and where the login never is. It should also run in a VM without `userns-remap`, whose Docker has the other image store. `old`: an agent, a `docker-jobs` and a Driftwatch from before logins, which has to be put at `/usr/local/bin/driftwatch-before` (a build of 02854e1) |
| `t16.sh plain`, `errors`, `stuck` | Files in memory and encrypted data: an AES-GCM input and results in memory while data streams are cut, and then a search of the whole disk for their plain text. Its control has the results in a folder, where the search has to find them. A folder in memory that is too small, a read function that fails, and one that never returns (about 3 minutes) |
| `speed.sh 3` | One large file and many small ones, compared with the prototype if it was built |

`away.sh 75` runs here instead of in a guest: Driftwatch is away during a job, and nginx answers 502. It needs two VMs, one with Driftwatch and the
agent and one with `dw`: `WORKER=c SUBMITTER=b scripts/e2e/jobs/away.sh 75` (without them: the VM without a name, and `b`). In one VM this can't be
tested. The mount's unwritten data fills the kernel's limit for it, then the kernel makes `dw` wait as well when it writes to the disk, and each waits
for the other. `away.sh` also shows how slowly another program on the worker writes meanwhile.

`power.sh` also runs here, with two VMs: `CONTROL=c` has Driftwatch and `dw`, `WORKER=w` the agent. A stand-in button switches the worker's VM, so a
wrong press shuts it down. `power.sh up` comes first, then `off`, `agent`, `away` (11 minutes) or `after` (13 minutes: turned off after its job), and `down` at the end. With `N=2` and two other VMs, a second
pair can run at the same time. Both VMs need `push.sh bin` before.

## The web UI

`ui.mjs` clicks through job keys, the machine's switch, the limits of both, and the LAN address in headless Chrome, while a job runs. It needs a fresh `ui.sh` each time,
since it revokes the key. The session is one of the VM's; the folder has to be in the repo, where the sandboxed `node` can read it.

```sh
out=target/e2e/ui; mkdir -p $out
scripts/e2e/jobs/vm.sh open 19444 &             # Driftwatch in the guest, at a port of this machine's 127.0.0.1
google-chrome-stable --headless=new --remote-debugging-port=9377 --user-data-dir=$PWD/$out/chrome --hide-scrollbars \
	--host-resolver-rules='MAP logs.lab:9443 127.0.0.1:19444' --ignore-certificate-errors about:blank &
scripts/e2e/jobs/vm.sh ssh 'bash /root/ui.sh' && (umask 077; scripts/e2e/jobs/vm.sh ssh 'cat /root/session' >$out/session)
node scripts/e2e/jobs/ui.mjs $out $out/session  # screenshots go to $out
crane export --platform linux/amd64 ghcr.io/moudoux/driftwatch:<a build from before jobs> - | tar -xO usr/local/bin/driftwatch >$out/old
scripts/e2e/jobs/vm.sh put $out/old /usr/local/bin/driftwatch-old
scripts/e2e/jobs/vm.sh ssh 'bash /root/ui.sh old' && node scripts/e2e/jobs/ui.mjs $out $out/session old
scripts/e2e/jobs/vm.sh ssh 'bash /root/ui.sh down'
```

While `power.sh off` runs, `ui.mjs $out $out/session starts` looks at the job that turns its machine on, and with `stops` while `power.sh after` runs, at what is said about turning it off. `takeover`, within 10 minutes after `power.sh off`, shuts the machine down in the browser before Driftwatch does. `vm.sh open` is then for the VM with Driftwatch.

The Jobs page and the log viewer have runs of their own. In one Chrome, one at a time: a tab in the background doesn't draw. With
a second VM, and a second Chrome whose debugging port is the last argument of `ui.mjs`, two can run at once.

```sh
scripts/e2e/jobs/vm.sh ssh 'bash /root/ui.sh empty' && (umask 077; scripts/e2e/jobs/vm.sh ssh 'cat /root/session' >$out/session)
node scripts/e2e/jobs/ui.mjs $out $out/session empty
node scripts/e2e/jobs/ui.mjs $out $out/session logins     # logins for private registries
node scripts/e2e/jobs/ui.mjs $out $out/session test       # the Test button
scripts/e2e/jobs/vm.sh ssh 'bash /root/ui.sh broken' && node scripts/e2e/jobs/ui.mjs $out $out/session broken
scripts/e2e/jobs/vm.sh ssh 'bash /root/ui.sh untested' && node scripts/e2e/jobs/ui.mjs $out $out/session untested
scripts/e2e/jobs/vm.sh ssh 'bash /root/ui.sh jobs' && node scripts/e2e/jobs/ui.mjs $out $out/session jobs
scripts/e2e/jobs/vm.sh ssh 'bash /root/ui.sh containers' && node scripts/e2e/jobs/ui.mjs $out $out/session containers
scripts/e2e/jobs/vm.sh ssh 'bash /root/ui.sh clean'
```

`VM_DIR=<folder>` puts the VM's files there, such as in a folder in memory: its disk grows to a few GB. The Debian image and the key are
taken from there too, or made.

`AWS_LC_SYS_USE_SYSTEM=0` matters on Arch, whose own AWS-LC the guest doesn't have.
