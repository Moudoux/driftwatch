#!/bin/bash
# In the guest: the control server with a proxy in front, one agent at 172.30.0.10 with its docker-jobs, and a submitter (uid
# 1000), which uses the library. Everything is set up through the web UI's API. One test at a time.
# shellcheck disable=SC2034,SC2086,SC2120 # used by the tests; paths, addresses and lists of options
AGENT=172.30.0.10
GUEST=$(ip -4 -o addr show scope global | grep -v docker | grep -v ' br-' | grep -o 'inet [0-9.]*' | head -1 | cut -d' ' -f2)
URL=https://logs.lab:9443
CERTS=/root/certs
OUT=/home/submitter/log
HOME_DIR=/home/submitter/files
SAFE=(--read-only --cap-drop ALL --security-opt no-new-privileges)
DOCKER_GROUP=$(getent group docker | cut -d: -f3)

say() { echo "[$(basename "$0" .sh)] $*"; }
fail() { say "FAILED: $*" && FAILED=1; }
ms() { echo $(($(date +%s%N) / 1000000)); }
eventually() { # seconds, command…
	local end=$((SECONDS + $1))
	shift
	until "$@" >/dev/null 2>&1; do
		[ $SECONDS -lt $end ] || return 1
		sleep 0.1
	done
}

web() { # method, path, body: as somebody who is signed in
	curl -sS --fail-with-body -X "$1" --cacert $CERTS/ca.pem --resolve "logs.lab:9443:$GUEST" -H @/root/session \
		-H "Origin: $URL" ${3:+-H 'Content-Type: application/json' --data-binary "$3"} "$URL/api$2"
}
front() {
	docker run -d --name lab-front --network agent-net -p "$GUEST:9443:9443" -u 1000:1000 "${SAFE[@]}" -v $CERTS/front:/certs:ro \
		localhost/lab:1 driftwatch-lab front tls=0.0.0.0:9443 to=lab-control:8080 cert=/certs/front.pem key=/certs/front-key.pem "$@" >/dev/null
}
control() {
	docker run -d --name lab-control --network agent-net --userns host -u "201000:$DOCKER_GROUP" "${SAFE[@]}" \
		-v /srv/control:/data -v /var/run/docker.sock:/var/run/docker.sock:ro -v $CERTS/ca.pem:/ca.pem:ro \
		-e DRIFTWATCH_MODE=control -e DRIFTWATCH_PUBLIC_URL=$URL -e DRIFTWATCH_DATA_DIR=/data -e DRIFTWATCH_HTTP_LISTEN=0.0.0.0:8080 \
		-e DRIFTWATCH_LOCAL=true -e DRIFTWATCH_LOCAL_DOCKER=unix:///var/run/docker.sock -e DRIFTWATCH_OIDC_CA_FILE=/ca.pem \
		-e DRIFTWATCH_LOG=info,driftwatch=debug localhost/lab:1 driftwatch >/dev/null
}
docker_jobs() {
	docker run -d --name lab-docker-jobs --network none --userns host -u "201000:$DOCKER_GROUP" "${SAFE[@]}" \
		-v /var/run/docker.sock:/var/run/docker.sock -v /srv/docker-jobs:/run/docker-jobs \
		-e DRIFTWATCH_MODE=docker-jobs -e DRIFTWATCH_JOBS_DOCKER=/run/docker-jobs/jobs.sock \
		-e DRIFTWATCH_JOBS_ADDRESS=$AGENT localhost/lab:1 driftwatch >/dev/null
}
docker_api() {
	docker run -d --name lab-docker-api --network agent-net --userns host -u "201000:$DOCKER_GROUP" "${SAFE[@]}" \
		-v /var/run/docker.sock:/var/run/docker.sock:ro localhost/lab:1 \
		driftwatch-lab docker-api listen=0.0.0.0:2375 socket=/var/run/docker.sock >/dev/null
}
agent() { # Not with `--userns host`: it has to have the ids that jobs have.
	docker run -d --name lab-agent --network agent-net --ip $AGENT -u 1000:1000 "${SAFE[@]}" -v /srv/docker-jobs:/run/docker-jobs \
		-e DRIFTWATCH_MODE=agent -e DRIFTWATCH_DOCKER=tcp://lab-docker-api:2375 -e DRIFTWATCH_JOBS_DOCKER=/run/docker-jobs/jobs.sock -e DRIFTWATCH_JOBS_ADDRESS=$AGENT \
		-e DRIFTWATCH_LOG=info,driftwatch=debug --env-file /root/agent.env localhost/lab:1 driftwatch >/dev/null
}
sign_in() { # a session in the database, instead of a passkey
	local token now
	token=$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')
	now=$(date +%s)
	(umask 077 && echo "Cookie: __Host-dw_session=$token" >/root/session)
	sqlite3 /srv/control/driftwatch.db "INSERT INTO passkeys (id, name, public_key, created_at) VALUES (X'00', 'lab', X'', $now);
		INSERT INTO sessions VALUES (X'$(printf %s "$token" | sha256sum | cut -d' ' -f1)', X'00', $now, $((now + 86400)));"
}
accepts() { [ "$(web GET /machines/worker/jobs | jq -r '.problem // "none"')" = none ]; }
up() { # options for the front
	clean
	install -d -o 201000 -g 201000 -m 700 /srv/control
	mkdir -p $HOME_DIR && chown submitter: $HOME_DIR
	docker_jobs
	docker_api
	control
	front "$@"
	eventually 20 curl -sf --cacert $CERTS/ca.pem --resolve "logs.lab:9443:$GUEST" $URL/ || fail "Driftwatch doesn't answer"
	sign_in
	web POST /agents '{"name": "Worker", "address": "172.30.0.10"}' | (umask 077 && jq -r .snippet.env | grep '^DRIFTWATCH_' >/root/agent.env)
	agent
	eventually 20 accepts || fail "the machine isn't ready: $(web GET /machines/worker/jobs)"
	web PUT /machines/worker/jobs '{"accepts": true}' >/dev/null
	# The address is found in Docker's list, and is in the key.
	[ "$(web GET /jobs/lan | jq -r .address)" = "$GUEST:9443" ] || fail "the LAN address wasn't found: $(web GET /jobs/lan)"
	web POST /jobs/keys "$(jq -n --argjson at $(($(date +%s) + 86400)) '{name: "lab", expiresAt: $at, permissions: {machines: ["worker"]}}')" |
		(umask 077 && jq -r .token >/home/submitter/key)
	chown submitter: /home/submitter/key
}
start() { # the job's command; its mounts in M, other options of the submitter in S
	: >$OUT && chown submitter: $OUT
	systemctl reset-failed lab-submitter 2>/dev/null
	systemd-run -q --collect --expand-environment=no --unit=lab-submitter --uid=1000 --gid=1000 -p LimitNOFILE=1024 -p StandardOutput=append:$OUT \
		-p StandardError=append:$OUT ${WRAP:-} /usr/local/bin/driftwatch-lab submit key=/home/submitter/key on=worker \
		image=localhost/lab:1 "mounts=${M:-$HOME_DIR:/data}" scratch=/scratch ${S:-} -- "$@"
	eventually 30 grep -q '^job ' $OUT || fail "the job wasn't accepted: $(tail -1 $OUT)"
	ID=$(sed -n 's/^job //p' $OUT)
}
logs() { sed -n 's/^log //p' $OUT; }
is_running() { [ "$(docker inspect -f '{{.State.Status}}' "driftwatch-job-$ID")" = running ]; }
running() {
	eventually 60 is_running || fail "it never ran: $(grep -v '^log' $OUT | tail -1)"
	docker ps -aq --no-trunc --filter "name=driftwatch-job-$ID" >/tmp/ids
}
code() { sed -n 's/^exit [A-Za-z]* \([^ ]*\).*/\1/p' $OUT; }
ended() { # waits for the end, which has to be a good one, or have the reason given. Then nothing may be left.
	eventually "${2:-90}" grep -q '^exit ' $OUT || fail "no end after ${2:-90} s: $(grep -v '^log' $OUT | tail -2)"
	say "$(grep '^exit ' $OUT)"
	[ "$(sed -n 's/^exit [A-Za-z]* [^ ]* \([^ ]*\).*/\1/p' $OUT)" = "${1:-none}" ] || fail "expected the reason ${1:-none}"
	sleep 0.5
	[ "$(stuck)" = "$NOTHING" ] || fail "left over: $(stuck)"
}
stuck() { # the job's processes in uninterruptible sleep, NFS mounts, the kernel's NFS clients, and what Docker still has
	local d
	d=$(for p in /proc/[0-9]*; do
		grep -q '^State:.D' "$p/status" && grep -qFf /tmp/ids "$p/cgroup" && echo "$(cat "$p/comm") in $(cat "$p/wchan")"
	done 2>/dev/null)
	echo "in D state: ${d:-none}; mounts: $(grep -c " nfs .*addr=$AGENT" /proc/mounts); clients: $(cat /proc/fs/nfsfs/servers 2>/dev/null | grep -ci ac1e000a); containers: $(docker ps -aq --filter label=driftwatch.job | wc -l); unused volumes: $(docker volume ls -qf dangling=true | wc -l)"
}
NOTHING="in D state: none; mounts: 0; clients: 0; containers: 0; unused volumes: 0"
is_clean() { [ "$(stuck)" = "$NOTHING" ]; }
cuts() { say "$(docker logs lab-front 2>/dev/null | tail -1)"; }
clean() {
	local old
	systemctl stop lab-submitter 2>/dev/null
	# While the agent is there, so that no mount waits for a port that is gone.
	if docker ps -q --filter name=lab-agent | grep -q . && ! is_clean; then
		web PUT /machines/worker/jobs '{"accepts": false}' >/dev/null 2>&1
		eventually 150 is_clean
	fi
	old=$(docker ps -aq --filter name=lab-)
	[ -z "$old" ] || docker rm -f -v $old >/dev/null
	rm -rf "$HOME_DIR" /srv/control
	: >/tmp/ids
}
finish() {
	[ -z "${FAILED:-}" ] || {
		docker logs lab-control 2>&1 | tail -15
		clean
		exit 1
	}
	clean
	say ok
	exit 0
}
