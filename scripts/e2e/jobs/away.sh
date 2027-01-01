#!/bin/bash
# shellcheck disable=SC2015,SC2016 # what is in single quotes is for the guest
# Driftwatch is away for a while during a job, and nginx answers 502: away.sh <seconds>
# Runs here, not in a guest, with two VMs: WORKER (default: the one without a name) has Driftwatch and the agent, SUBMITTER
# (default: b) has `dw`. On one machine, the kernel makes dw wait until the mount has written its data, and that waits for dw.
set -u
cd "$(dirname "$0")" || exit 1
WORKER=${WORKER-} SUBMITTER=${SUBMITTER-b}
MIB=4096
say() { echo "[away $1 s] ${*:2}"; }
# Both run a script from stdin, with lib.sh.
on() { (echo '. /root/lib.sh; {' && cat && echo '} </dev/null') | VM=$1 ./vm.sh ssh bash -s -- "${@:2}"; }
fail() {
	say "$secs" "FAILED: $*"
	on "$SUBMITTER" <<<'tail -3 $OUT.err; systemctl stop lab-submitter'
	on "$WORKER" <<<'docker logs lab-control 2>&1 | tail -5; docker start lab-control >/dev/null; clean'
	exit 1
}
secs=$1
address() { docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "driftwatch-jobs-lab${1:+-$1}"; }
to=$(address "$WORKER")
on "$SUBMITTER" <<<'clean' && on "$WORKER" <<<'up' || fail "Driftwatch didn't start"
# The throwaway key of this test, and the worker's address in place of this guest's own, which is the same in every VM.
VM=$WORKER ./vm.sh ssh 'cat /home/submitter/key' | VM=$SUBMITTER ./vm.sh ssh 'umask 077 && cat >/home/submitter/key && chown submitter: /home/submitter/key'
apart() { # the guests as they were, for the other tests
	on "$SUBMITTER" "$to" <<<'iptables -t nat -D OUTPUT -d "$GUEST" -p tcp --dport 9443 -j DNAT --to-destination "$1:9443"; ip route del "$1"'
	on "$WORKER" "$(address "$SUBMITTER")" <<<'ip route del "$1"'
}
trap 'apart 2>/dev/null' EXIT
# Without these routes, each guest would look for the other one in its own Docker network, which has the same addresses.
on "$WORKER" "$(address "$SUBMITTER")" <<<'ip route replace "$1" via 10.0.2.2'
on "$SUBMITTER" "$to" <<'E' || fail "no way to the worker"
ip route replace "$1" via 10.0.2.2
iptables -t nat -I OUTPUT -d "$GUEST" -p tcp --dport 9443 -j DNAT --to-destination "$1:9443"
mkdir -p $HOME_DIR && chown submitter: $HOME_DIR
E
other() { # how fast another program on the worker writes to its disk
	on "$WORKER" <<'E'
s=$(ms)
timeout 15 dd if=/dev/zero of=/root/other bs=64k count=3200 2>/dev/null
echo "$(($(stat -c %s /root/other) / 1048576)) MiB in $(($(ms) - s)) ms"
rm -f /root/other
E
}
say "$secs" "another program on the worker, before: $(other)"
id=$(on "$SUBMITTER" "$MIB" <<'E'
start sh -c "driftwatch-lab write path=/data/big mib=$1 & w=\$!; driftwatch-lab names dir=/data seconds=5 worker=1 && wait \$w" >&2
echo "$ID"
E
)
size() { on "$SUBMITTER" <<<'du -m $HOME_DIR/big 2>/dev/null | cut -f1'; }
on "$WORKER" "$id" <<<'ID=$1; running; [ -z "${FAILED:-}" ] && sleep 1 && docker stop -t 0 lab-control >/dev/null' || fail "it never ran"
start=$SECONDS
sleep 2
before=$(size)
[ "$before" -lt $MIB ] || fail "the test was too slow: everything was written before"
say "$secs" "away at $before MiB; another program on the worker: $(other)"
while [ $((SECONDS - start)) -lt "$secs" ]; do sleep 0.5; done
after=$(size)
# The file system writes a block of its own for the file, and du rounds up.
[ "$after" -le $((before + 1)) ] || fail "something was written without Driftwatch: $before, then $after MiB"
on "$WORKER" "$id" <<<'ID=$1; is_running && docker start lab-control >/dev/null' || fail "the job didn't wait"
on "$SUBMITTER" "$MIB" <<'E' || fail "see above"
s=$(ms)
ended
say "over $(($(ms) - s)) ms after Driftwatch was back; $(logs | grep errors)"
[ "$(code)" = 0 ] && [ "$(logs | grep -c ' 0 errors')" = 1 ] || fail "false errors"
driftwatch-lab verify-big path=$HOME_DIR/big mib="$1" || fail "wrong contents"
clean
[ -z "${FAILED:-}" ]
E
on "$WORKER" <<<'eventually 5 is_clean || fail "left over: $(stuck)"; clean; [ -z "${FAILED:-}" ]' || fail "the worker isn't clean"
say "$secs" ok
