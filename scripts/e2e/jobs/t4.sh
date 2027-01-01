#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# What survives whom: t4.sh submitter|agent
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
up
if [ "$1" = submitter ]; then
	start driftwatch-lab write path=/data/big mib=8192
	until_phase running
	sleep 2
	systemctl kill -s KILL lab-submitter
	say "submitter killed at $(du -m $HOME_DIR/big | cut -f1) MiB"
	sleep 4
	[ "$(status | jq -r .phase)" = running ] || fail "the job should wait"
	remove
	finish
fi
start driftwatch-lab write path=/data/big mib=3072
until_phase running
sleep 1.5
docker restart -t 0 lab-agent >/dev/null
at=$(du -m $HOME_DIR/big | cut -f1)
say "agent restarted at $at MiB"
agent_answers
[ "$(api GET /v1/jobs | jq .holding)" = true ] || fail "the agent doesn't hold its ports"
sleep 3
[ "$(du -m $HOME_DIR/big | cut -f1)" -lt 3072 ] || fail "the test was too slow: everything was written before"
[ "$(docker inspect -f '{{.State.Status}}' "driftwatch-job-$ID")" = running ] || fail "the job didn't wait"
known
ended
synced
driftwatch-lab verify-big path=$HOME_DIR/big mib=3072 || fail "wrong contents"
remove

say "a job is killed with writes on their way, while the agent is down"
ID=$(random) EXPORT=/$(random)
systemctl stop lab-submitter
submitter $HOME_DIR
start driftwatch-lab write path=/data/big2 mib=8192
until_phase running
sleep 1.5
remember
docker stop -t 0 lab-agent >/dev/null
timeout 5 docker kill "driftwatch-job-$ID" >/dev/null 2>&1
docker start lab-agent >/dev/null
agent_answers
s=$(ms)
api PUT /v1/jobs '{"jobs": {}}' >/dev/null
for _ in $(seq 300); do
	[ "$(stuck)" = "$NOTHING" ] && break
	sleep 0.1
done
say "gone $(($(ms) - s)) ms after the agent knew which jobs exist"
[ "$(stuck)" = "$NOTHING" ] || fail "left over: $(stuck)"
finish
