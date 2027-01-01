# Jobs in a virtual machine

The unit tests have no kernel that mounts anything. These do: Debian 13 with rootful Docker and `userns-remap`, in QEMU inside a
rootless container, so nothing has to be installed here. The control server, the agent, `docker-jobs` and the keeper are the
product's, and everything is set up through the web UI's API (only the session comes straight from the database). The programs in
`crates/driftwatch-lab` are the submitter (`submit`, with the real library) and the reverse proxy (`front`, which can cut streams). The
proxy's port is published on the guest's own address, so Driftwatch has to find its LAN address by itself.

```sh
AWS_LC_SYS_USE_SYSTEM=0 cargo build --release -p driftwatch -p driftwatch-lab
scripts/e2e/jobs/vm.sh up                       # about 440 MB the first time; its files are in target/e2e/jobs-vm
scripts/e2e/jobs/vm.sh ssh 'ls /root/ready'     # exists after a few minutes, when Docker is installed
scripts/e2e/jobs/push.sh bin                    # without `bin`: the scripts only
scripts/e2e/jobs/vm.sh ssh 'bash /root/t1.sh'
scripts/e2e/jobs/vm.sh down
```

One test at a time: they share the names of their containers.

| Test | What it shows |
|---|---|
| `t1.sh` | A whole job: ids, two mounts of which one is read-only, a variable, a scratch folder that the image has too |
| `t2.sh` | Late `mmap` writes arrive before the job ends, and writes that a full disk refused are reported |
| `t3.sh 30 600` | No false errors while streams are cut. Control: `t3.sh 30 600 answers=0` has to show some |
| `t4.sh submitter`, `t4.sh control`, `t4.sh agent` | The submitter is killed, and its job is lost after 2 minutes; the control server restarts during a job; the agent does, and is down while a job is killed and cancelled |
| `t8.sh 444`, `t8.sh 000` | More read-only files open at once than the library keeps descriptors |
| `t9.sh 4 300 400` | A late write never replaces a newer one. Control: `answers=0` has to find some that did |
| `t10.sh crash`, then `t10.sh check` | The worker loses its power during a job. The guest needs half a minute in between |
| `speed.sh 3` | One large file and many small ones, compared with the prototype if it was built |

`AWS_LC_SYS_USE_SYSTEM=0` matters on Arch, whose own AWS-LC the guest doesn't have.
