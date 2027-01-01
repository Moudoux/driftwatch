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
remove

say "a submitter whose disk is full"
clean
mkdir -p $HOME_DIR && mount -t tmpfs -o size=64m tmpfs $HOME_DIR
trap 'umount -l $HOME_DIR 2>/dev/null' EXIT
ID=$(random) EXPORT=/$(random)
chown submitter: $HOME_DIR
relay && docker_jobs && agent && submitter $HOME_DIR && agent_answers
api PUT /v1/jobs '{"jobs": {}}' >/dev/null
start driftwatch-lab mmap-write path=/data/out size=$size idle=0
ended writesUnconfirmed
[ "$(status | jq .exitCode)" = 0 ] || fail "the job itself should have seen nothing"
remove
systemctl stop lab-submitter && umount $HOME_DIR
finish
