#!/bin/bash
# What ui.mjs looks at from outside: everything is set up, and a job runs until its key is revoked. `ui.sh old` puts
# an agent from before jobs in the place of this one: /usr/local/bin/driftwatch-old. `ui.sh down` checks how the job ended.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
case "${1:-}" in
'')
	up
	start sleep 900
	running
	[ -z "${FAILED:-}" ] || finish
	say "a job runs"
	;;
old)
	docker rm -f -v lab-agent >/dev/null
	docker run -d --name lab-agent --network agent-net --ip $AGENT -u 1000:1000 "${SAFE[@]}" -e DRIFTWATCH_MODE=agent \
		-e DRIFTWATCH_DOCKER=tcp://lab-docker-api:2375 -v /usr/local/bin/driftwatch-old:/usr/local/bin/driftwatch:ro --env-file /root/agent.env localhost/lab:1 driftwatch >/dev/null
	;;
down)
	ended "failed (keyRevoked)"
	finish
	;;
esac
