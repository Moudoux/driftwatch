#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# What survives whom: t4.sh submitter|control|agent|mount
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
up
written() { du -m "$HOME_DIR/$1" | cut -f1; }
if [ "$1" = submitter ]; then
	start driftwatch-lab write path=/data/big mib=8192
	running
	sleep 2
	systemctl kill -s KILL lab-submitter
	say "submitter killed at $(written big) MiB"
	s=$SECONDS
	sleep 100
	is_running || fail "the job should wait for 2 minutes"
	eventually 40 is_clean || fail "left over: $(stuck)"
	say "gone after $((SECONDS - s)) s"
	docker logs lab-control 2>&1 | grep -q "job $ID: Lost" || fail "it isn't lost"
	finish
fi
if [ "$1" = mount ]; then
	# The control server restarts while the job's mount hangs. The submitter stands still from before the mount until then, or
	# the mount would be done at once.
	(docker events --filter type=volume --filter event=create | head -1 >/dev/null && systemctl kill -s STOP $UNIT) &
	sleep 0.5
	start sh -c 'echo "it went on" >/data/result; cat /data/result; exit 5'
	hangs() { docker ps -a | grep -q "driftwatch-job-$ID-keeper" && ! timeout 2 docker inspect "driftwatch-job-$ID-keeper"; }
	eventually 20 hangs || fail "no mount hangs, or Docker answers all the same"
	s=$SECONDS
	docker restart -t 0 lab-control >/dev/null
	systemctl kill -s CONT $UNIT
	sleep 5
	hangs >/dev/null 2>&1 || fail "the mount didn't wait for the control server"
	ended "done" 150
	say "over $((SECONDS - s)) s after the restart"
	[ "$(code)" = 5 ] && [ "$(logs)" = "it went on" ] && [ "$(cat "$HOME_DIR/result")" = "it went on" ] || fail "wrong results: [$(code)] $(logs)"
	finish
fi
start driftwatch-lab write path=/data/big mib=3072
running
sleep 1
docker restart -t 0 "lab-$1" >/dev/null
at=$(written big)
say "$1 restarted at $at MiB"
[ "$at" -lt 3072 ] || fail "the test was too slow: everything was written before"
ended
driftwatch-lab verify-big path=$HOME_DIR/big mib=3072 || fail "wrong contents"
[ "$1" = agent ] || finish

say "a job is killed with writes on their way, while the agent is down"
start driftwatch-lab write path=/data/big2 mib=8192
running
sleep 1.5
docker stop -t 0 lab-agent >/dev/null
timeout 5 docker kill "driftwatch-job-$ID" >/dev/null 2>&1
systemctl kill -s TERM lab-submitter # cancels the job
docker start lab-agent >/dev/null
s=$(ms)
ended cancelled
say "gone $(($(ms) - s)) ms after the agent was back"
[ "$(code)" = 143 ] || fail "another exit code"
finish
