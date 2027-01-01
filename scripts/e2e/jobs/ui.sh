#!/bin/bash
# What ui.mjs looks at from outside: everything is set up, and a job runs until its key is revoked. `ui.sh old` puts
# an agent from before jobs in the place of this one: /usr/local/bin/driftwatch-old. `ui.sh down` checks how the job ended.
# For the Jobs page: `ui.sh empty` has no job yet, then `ui.sh jobs` adds some in every state. `ui.sh containers` has containers
# that say something, stop, start again and go away. For the Test button, after `empty`: `ui.sh broken` closes the ports for its mount, and
# `ui.sh untested` has a docker-jobs from before it, /usr/local/bin/driftwatch-untested. `ui.sh clean` removes everything.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
case "${1:-}" in
'')
	up
	# A power button at an address where there is none. Driftwatch reads it at the next change to the machine.
	sqlite3 /srv/control/driftwatch.db "PRAGMA busy_timeout = 5000;
		INSERT INTO machine_power (machine, control) VALUES ('worker', '{\"kind\":\"powerButton\",\"address\":\"192.0.2.1\",\"username\":\"power\",\"password\":\"none\"}');" >/dev/null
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
empty)
	up
	say "no job yet"
	;;
jobs)
	# shellcheck disable=SC2016
	start sh -c 'seq -f "out %.0f" 1 60000; seq -f "err %.0f" 1 30000 >&2; echo last; exit 3'
	ended
	S="--timeout 2s --cpus 1.5 --memory 512m" start sh -c 'echo working; echo "something is wrong" >&2; sleep 60'
	ended "failed (timeout)"
	start true
	ended
	# 60 from earlier days, made from the last one. Its log has different faults in some of them.
	sqlite3 /srv/control/driftwatch.db "PRAGMA busy_timeout = 5000;
		WITH RECURSIVE n(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM n WHERE n < 60)
			INSERT INTO jobs SELECT printf('old%029d', n), key_id, 'Earlier', machine, spec, image_id, state, outcome, port, export_path,
				resume_hash, agent_hash, created_at - n * 7200, started_at - n * 7200, ended_at - n * 7200, 1 FROM jobs, n WHERE id = '$ID';
		UPDATE jobs SET state = 'failed', removed = 0, machine = 'gone', outcome = '{\"state\":\"failed\",\"reason\":\"machineLost\",\"message\":\"the machine was away for too long\"}'
			WHERE id = printf('old%029d', 3);
		INSERT INTO job_logs VALUES (printf('old%029d', 1), 50, 0, 1, strftime('%s'), CAST('o1798761600000000 the only line' || char(10) AS BLOB)),
			(printf('old%029d', 2), 50, 0, 0, strftime('%s'), NULL);" >/dev/null
	# One that runs, with the machine's limits for CPUs and memory, and three that wait for it.
	web PUT /machines/worker/jobs '{"limits": {"cpus": 2, "memoryMb": 1024}}' >/dev/null
	# shellcheck disable=SC2016
	start sh -c 'i=0; while :; do i=$((i + 1)); echo "tick $i"; sleep 0.3; done'
	running
	n=2
	for what in 'sleep 900' 'echo first; sleep 6; echo last' 'echo hello; sleep 900'; do
		UNIT=lab-submitter-$n OUT=$OUT-$n start sh -c "$what"
		n=$((n + 1))
	done
	[ -z "${FAILED:-}" ] || finish
	say "one job runs and three wait"
	;;
broken)
	docker rm -f -v lab-control >/dev/null # with the results of earlier tests
	control
	eventually 20 accepts || fail "the machine isn't ready"
	iptables -I OUTPUT -d "$AGENT" -p tcp --dport 20490:20505 -j REJECT
	;;
untested)
	iptables -D OUTPUT -d "$AGENT" -p tcp --dport 20490:20505 -j REJECT 2>/dev/null
	docker rm -f -v lab-control lab-docker-jobs >/dev/null
	control
	docker_jobs -v /usr/local/bin/driftwatch-untested:/usr/local/bin/driftwatch:ro
	eventually 20 accepts || fail "the machine isn't ready"
	;;
containers)
	docker rm -f -v lab-ticks lab-tocks lab-brief >/dev/null 2>&1
	for name in ticks tocks; do
		# shellcheck disable=SC2016
		docker run -d --name lab-$name --network none --restart always --label com.docker.compose.project=lab-demo --label com.docker.compose.service=$name \
			localhost/lab:1 sh -c 'for i in $(seq 50); do echo "'$name' $i"; echo "wrong $i" >&2; sleep 0.2; done' >/dev/null
	done
	docker run -d --rm --init --name lab-brief --network none localhost/lab:1 sh -c 'echo hello; sleep 25; echo bye' >/dev/null
	say "containers that say something"
	;;
clean)
	iptables -D OUTPUT -d "$AGENT" -p tcp --dport 20490:20505 -j REJECT 2>/dev/null
	finish
	;;
down)
	ended "failed (keyRevoked)"
	finish
	;;
esac
