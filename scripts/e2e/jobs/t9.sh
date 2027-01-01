#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# A file is written in place again and again while streams are cut. A write from a broken stream must not land after a newer
# one: t9.sh <MiB> <passes> <average ms between cuts> [submitter options] [front options]
# One write in 32 takes 300 ms on the submitter's side, or there is nothing to find. The file has to be small: one pass must
# take less time than that. The order of the writes on the submitter's disk is checked too, since the next pass hides most late
# ones. `answers=0` is the control, which has to find some. Only data streams are cut: the repeat has to come while the first copy
# still waits, and a submitter that has to connect again first takes too long for that.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
WRITES=/home/submitter/writes
rm -f $WRITES
WRAP="/usr/bin/strace -f --seccomp-bpf -qq -xx -s 16 -o $WRITES -e trace=pwrite64 -e inject=pwrite64:delay_enter=300000:when=8+32"
up "cut=$3" data=1 ${5:-}
S=${4:-} start driftwatch-lab write path=/data/big "mib=$1" "passes=$2"
ended none 120
logs
cuts
driftwatch-lab verify-big path=$HOME_DIR/big "mib=$1" "passes=$2" || { [ "${4:-}" = answers=0 ] || fail "old data"; }
systemctl stop lab-submitter 2>/dev/null # strace has written its whole list
if driftwatch-lab write-order path=$WRITES; then
	[ "${4:-}" != answers=0 ] || fail "the control found nothing, so the test proves nothing"
else
	[ "${4:-}" = answers=0 ] || fail "late or repeated writes"
fi
finish
