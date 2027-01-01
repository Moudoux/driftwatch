#!/bin/bash
# shellcheck disable=SC2016,SC2119,SC2120,SC2329 # nginx has variables of its own; functions of lib.sh with options that are mostly left out
# The Test button: t13.sh speed|job|control|agent|broken|old
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
press() { web POST /machines/worker/jobs/test; }
report() { web GET /machines/worker/jobs/test; }
is_done() { [ "$(report | jq '.running // false')" = false ]; } # it is `null` after a restart of Driftwatch
rows() { sqlite3 /srv/control/driftwatch.db "SELECT COUNT(*) FROM jobs WHERE json_extract(spec, '$.test') IS NOT NULL"; }
in_memory() { docker exec lab-control sh -c 'ls /dev/shm 2>/dev/null | wc -l'; }
gone() { [ "$(stuck), $(rows) rows, $(in_memory) folders" = "$NOTHING, 0 rows, 0 folders" ]; }
expect() { # the part that fails, or `null`, and what it says
	local is
	eventually 100 is_done || fail "no end: $(report)"
	is=$(report)
	say "$(jq -c 'if .failed then .failed else del(.startedAt, .running, .decided, .failed) end' <<<"$is")"
	[ "$(jq -r .failed.part <<<"$is")" = "$1" ] || fail "expected $1"
	case "$is" in *"${2:-}"*) ;; *) fail "it doesn't say: $2" ;; esac
	sleep 0.5
	gone || fail "left over: $(stuck), $(rows) rows, $(in_memory) folders"
}
again() { # a container of Driftwatch with other options
	docker rm -f -v "lab-$1" >/dev/null
	"${1/-/_}" "${@:2}"
	eventually 20 accepts
}
up
case "$1" in
speed)
	for _ in 1 2 3 4 5; do
		press >/dev/null
		s=$(ms)
		expect null
		say "in $(($(ms) - s)) ms"
	done
	start sh -c "driftwatch-lab write path=/data/big mib=1024 && driftwatch-lab small dir=/data count=2000"
	ended
	logs | sed 's/^/a job: /'
	;;
job)
	# It comes first, and the test is refused.
	start sleep 4
	said=$(press 2>/dev/null)
	case "$said" in *"a job waits or runs"*) say "$said" ;; *) fail "it wasn't refused: $said" ;; esac
	ended
	# It comes during a test.
	press >/dev/null
	start true
	said=$(job | jq -r .detail)
	case "$said" in *"is being tested"*) say "the job waits: $said" ;; *) fail "the job didn't wait: $(job)" ;; esac
	ended
	expect null
	[ "$(web GET /jobs | jq '(.open + .ended) | length')" = 2 ] || fail "the test is in the list"
	;;
control | agent)
	# At many moments, from before the machine has it until it is over.
	for after in 0 0.1 0.2 0.3 0.4 0.5 0.6 0.8 1 1.3; do
		press >/dev/null || fail "refused after the one before"
		sleep $after
		docker kill "lab-$1" >/dev/null
		had="$(docker ps -aq --filter label=driftwatch.job | wc -l) containers, $(rows) rows"
		docker start "lab-$1" >/dev/null
		eventually 60 gone || fail "left over after $after s: $(stuck), $(rows) rows, $(in_memory) folders"
		eventually 20 accepts
		eventually 60 is_done || fail "no end: $(report)"
		say "killed after $after s, with $had: $(report | jq -c 'if . == null then . else .failed end')"
	done
	press >/dev/null
	expect null
	;;
broken)
	again control --shm-size 16m
	press >/dev/null
	expect driftwatch "No space left"
	again control --ipc none
	press >/dev/null
	expect driftwatch "No such file"
	again control
	# nginx takes the header away from what the agent asks for, and not from Driftwatch's look at itself.
	conf=$(sed '0,/location \/ {/s//location ~ ^\/api\/v1\/agent { proxy_set_header Upgrade ""; proxy_set_header Connection ""; proxy_set_header Host $host; proxy_pass http:\/\/$upstream:8080; }\n        location \/ {/' /root/run/nginx.conf)
	echo "$conf" >/root/run/nginx.conf # the same file: the container has only this one
	docker exec lab-nginx nginx -s reload 2>/dev/null
	sleep 1
	press >/dev/null
	expect lan "Upgrade"
	docker rm -f lab-nginx >/dev/null && nginx lab-control && sleep 1
	# Only the agent can't get there.
	iptables -I DOCKER-USER -s "$AGENT" -p tcp --dport 443 -j DROP
	iptables -I INPUT -s "$AGENT" -p tcp --dport 9443 -j DROP
	press >/dev/null
	expect lan
	iptables -D DOCKER-USER -s "$AGENT" -p tcp --dport 443 -j DROP
	iptables -D INPUT -s "$AGENT" -p tcp --dport 9443 -j DROP
	# The machine has no network for the mount: the port that the kernel asks is closed to it.
	iptables -I OUTPUT -d "$AGENT" -p tcp --dport 20490:20499 -j REJECT
	press >/dev/null
	expect mount "couldn't mount the files: "
	iptables -D OUTPUT -d "$AGENT" -p tcp --dport 20490:20499 -j REJECT
	press >/dev/null
	expect null
	;;
old) # with a build that has jobs, but is from before the Test button
	older=(-v /usr/local/bin/driftwatch-untested:/usr/local/bin/driftwatch:ro)
	for one in agent docker-jobs; do
		again $one "${older[@]}"
		[ "$(web GET /machines/worker/jobs | jq .worker.tests)" = false ] || fail "the web UI doesn't know"
		press >/dev/null
		expect machine "too old for a test"
		# It still runs jobs.
		start true
		ended
		again $one
	done
	docker stop -t 0 lab-agent >/dev/null
	press >/dev/null
	expect machine
	docker start lab-agent >/dev/null
	eventually 20 accepts
	press >/dev/null
	expect null
	;;
esac
finish
