#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# The worker loses its power during a job: `t10.sh crash`, and `t10.sh check` once the guest is up again.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
if [ "$1" = crash ]; then
	up
	start sleep 600
	running
	echo "$ID" >/root/crashed
	sync
	echo b >/proc/sysrq-trigger
fi
ID=$(cat /root/crashed)
say "Docker says: $(docker inspect -f '{{.State.Status}} {{.State.ExitCode}}, started {{.State.StartedAt}}' "driftwatch-job-$ID"); up since $(uptime -s)"
is_running && fail "the job survived, so this tests nothing"
docker start lab-docker-jobs lab-docker-api lab-control lab-front lab-agent >/dev/null
# The submitter is gone too, but 2 minutes are much longer than this takes.
says() { docker logs lab-control 2>&1 | grep "job $ID: Failed"; }
eventually 60 says || fail "nothing was decided"
say "$(says)"
says | grep -q 'the machine' || fail "another reason"
eventually 10 is_clean || fail "left over: $(stuck)"
finish
