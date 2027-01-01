#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# The keeper: writes through mmap that are on their way when the job ends, and writes that the submitter can't take.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
size=$((256 << 20))
up
start driftwatch-lab mmap-write path=/data/out size=$size idle=2
ended
driftwatch-lab verify path=$HOME_DIR/out size=$size || fail "not everything had arrived"

say "a submitter whose disk is full"
mount -t tmpfs -o size=64m tmpfs $HOME_DIR
trap 'umount -l $HOME_DIR 2>/dev/null' EXIT
chown submitter: $HOME_DIR
start driftwatch-lab mmap-write path=/data/out size=$size idle=0
ended "failed (writesUnconfirmed)"
# The container itself saw nothing and ended with 0.
[ "$(code)" = 125 ] || fail "dw says that all is well"
umount $HOME_DIR
finish
