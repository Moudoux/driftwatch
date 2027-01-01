#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# The worker loses its power during a job: `t10.sh crash`, and `t10.sh check` once the guest is up again.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
if [ "$1" = crash ]; then
	up
	start sh -c 'echo before; sleep 600'
	running
	eventually 10 grep -q before $OUT || fail "it said nothing"
	echo "$ID" >/root/crashed
	sync
	# After this has returned: the connection that started it would never end.
	setsid sh -c 'sleep 1; echo b >/proc/sysrq-trigger' >/dev/null 2>&1 &
	exit 0
fi
ID=$(cat /root/crashed)
say "Docker says: $(docker inspect -f '{{.State.Status}} {{.State.ExitCode}}, started {{.State.StartedAt}}' "driftwatch-job-$ID"); up since $(uptime -s)"
is_running && fail "the job survived, so this tests nothing"
docker start lab-docker-jobs lab-docker-api lab-control lab-nginx lab-agent >/dev/null
# The submitter is gone too, but 2 minutes are much longer than this takes.
says() { docker logs lab-control 2>&1 | grep "job $ID: Failed"; }
eventually 60 says || fail "nothing was decided"
say "$(says)"
says | grep -q 'the machine' || fail "another reason"
eventually 10 is_clean || fail "left over: $(stuck)"
say "log: $(job | jq -c .log)"
[ "$(stored | jq -r 'select(.k == "l") | .m')" = before ] || fail "the log from before isn't stored: $(stored)"
finish
