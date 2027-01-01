#!/bin/bash
# In the guest: one agent at 172.30.0.10 with its docker-jobs, a relay that stands in for Driftwatch, and a submitter (uid
# 1000). One test at a time: an agent removes every job that it isn't told about.
# shellcheck disable=SC2034,SC2086,SC2120 # used by the tests; paths, addresses and lists of options
HOST=172.30.0.1
AGENT=172.30.0.10
CERTS=/root/certs
HOME_DIR=/home/submitter/files
SAFE=(--read-only --cap-drop ALL --security-opt no-new-privileges)

say() { echo "[$(basename "$0" .sh)] $*"; }
fail() { say "FAILED: $*" && FAILED=1; }
random() { head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n'; }
ms() { echo $(($(date +%s%N) / 1000000)); }

api() { # method, path, body
	curl -sS --fail-with-body -X "$1" --cacert $CERTS/ca.pem --cert $CERTS/control.pem --key $CERTS/control-key.pem \
		--resolve "lab.agent.driftwatch:7443:$AGENT" ${3:+--data-binary "$3"} "https://lab.agent.driftwatch:7443$2"
}
relay() {
	systemd-run -q --collect --unit=lab-relay driftwatch-lab relay tls=$HOST:9443 plain=$HOST:9100 \
		cert=$CERTS/relay.pem key=$CERTS/relay-key.pem "$@"
}
submitter() { # mounts, options
	systemd-run -q --collect --unit=lab-submitter --uid=1000 --gid=1000 -p LimitNOFILE=1024 ${WRAP:-} \
		/usr/local/bin/driftwatch-lab serve "mounts=$1" "export=$EXPORT" "job=$ID" server=$HOST:9100 "${@:2}"
}
docker_jobs() {
	docker run -d --name lab-docker-jobs --network none --userns host -u "201000:$(getent group docker | cut -d: -f3)" "${SAFE[@]}" \
		-v /var/run/docker.sock:/var/run/docker.sock -v /srv/docker-jobs:/run/docker-jobs \
		-e DRIFTWATCH_MODE=docker-jobs -e DRIFTWATCH_JOBS_DOCKER=/run/docker-jobs/jobs.sock \
		-e DRIFTWATCH_JOBS_ADDRESS=$AGENT localhost/lab:1 driftwatch >/dev/null
}
agent() {
	docker run -d --name lab-agent --network agent-net --ip $AGENT -u 1000:1000 "${SAFE[@]}" \
		-v /srv/docker-jobs:/run/docker-jobs -e DRIFTWATCH_JOBS_DOCKER=/run/docker-jobs/jobs.sock \
		-e DRIFTWATCH_JOBS_ADDRESS=$AGENT -e DRIFTWATCH_LOG=info,driftwatch=debug \
		-e DRIFTWATCH_CA="$(base64 -w0 $CERTS/ca.pem)" -e DRIFTWATCH_CERT="$(base64 -w0 $CERTS/agent.pem)" \
		-e DRIFTWATCH_KEY="$(base64 -w0 $CERTS/agent-key.pem)" localhost/lab:1 driftwatch >/dev/null
}
agent_answers() {
	for _ in $(seq 50); do
		api GET /v1/jobs >/dev/null 2>&1 && return
		sleep 0.1
	done
	fail "the agent doesn't answer: $(docker logs lab-agent 2>&1 | tail -3)"
}
up() { # options for the relay; for the submitter in S, its mounts in M
	clean
	ID=$(random) EXPORT=/$(random)
	mkdir -p $HOME_DIR && chown submitter: $HOME_DIR
	relay "$@"
	docker_jobs
	agent
	submitter "${M:-$HOME_DIR}" ${S:-}
	agent_answers
	api PUT /v1/jobs '{"jobs": {}}' >/dev/null
	local worker
	worker=$(api GET /v1/jobs)
	[ "$(jq -r .ready <<<"$worker")" = true ] || fail "not ready: $worker"
	[ "$(jq -r .idShift <<<"$worker")" = 200000 ] || fail "wrong shift: $worker"
}
data() {
	jq -n --rawfile ca $CERTS/ca.pem '{address: "172.30.0.1:9443", serverName: "relay.lab", ca: $ca, token: "lab"}'
}
start() { # the job's command; other fields in J
	jq -n --argjson data "$(data)" --arg export "$EXPORT" --argjson more "${J:-{\}}" '{image: "localhost/lab:1", args: $ARGS.positional,
		user: {ids: {uid: 1000, gid: 1000}}, mounts: [{target: "/data"}], scratch: ["/scratch"], network: "none",
		timeout: 3600, port: 20490, exportPath: $export, data: $data} + $more' --args -- "$@" >/tmp/job.json
	api POST "/v1/jobs/$ID" @/tmp/job.json || fail "the job wasn't taken"
}
known() { # tells a new agent about the job
	api PUT /v1/jobs "$(jq -n --argjson data "$(data)" --arg id "$ID" '{jobs: {($id): {port: 20490, timeout: 3600, data: $data}}}')" >/dev/null
}
status() { api GET /v1/jobs | jq -c --arg id "$ID" '.jobs[] | select(.id == $id) | del(.id, .port, .startedAt)'; }
until_phase() { # phase, seconds
	local end=$((SECONDS + ${2:-60}))
	while [ $SECONDS -lt $end ]; do
		case "$(status 2>/dev/null | jq -r .phase)" in "$1" | ended) return ;; esac
		sleep 0.1
	done
	fail "not $1 after ${2:-60} s: $(status)"
}
logs() { docker logs "driftwatch-job-$ID" 2>&1; }
ended() { # waits for the end, which has to be a good one, or have the reason given
	until_phase ended "${2:-90}"
	local s
	s=$(status)
	say "$s"
	[ "$(jq -r '.reason // "none"' <<<"$s")" = "${1:-none}" ] || fail "expected the reason ${1:-none}"
}
remember() { docker ps -aq --no-trunc --filter "name=driftwatch-job-$ID" >/tmp/ids; }
stuck() { # the job's processes in uninterruptible sleep, NFS mounts, the kernel's NFS clients, and what Docker still has
	local d
	d=$(for p in /proc/[0-9]*; do
		grep -q '^State:.D' "$p/status" && grep -qFf /tmp/ids "$p/cgroup" && echo "$(cat "$p/comm") in $(cat "$p/wchan")"
	done 2>/dev/null)
	echo "in D state: ${d:-none}; mounts: $(grep -c " nfs .*addr=$AGENT" /proc/mounts); clients: $(grep -ci ac1e000a /proc/fs/nfsfs/servers); containers: $(docker ps -aq --filter label=driftwatch.job | wc -l); unused volumes: $(docker volume ls -qf dangling=true | wc -l)"
}
NOTHING="in D state: none; mounts: 0; clients: 0; containers: 0; unused volumes: 0"
remove() { # the end of a job, which has to leave nothing
	remember
	local s
	s=$(ms)
	api DELETE "/v1/jobs/$ID" || fail "not removed"
	say "removed in $(($(ms) - s)) ms"
	sleep 0.5
	[ "$(stuck)" = "$NOTHING" ] || fail "left over: $(stuck)"
}
synced() {
	systemctl kill -s USR2 lab-submitter
	for _ in $(seq 100); do
		journalctl -q -o cat -u lab-submitter --since "@$STARTED" | grep -q '^synced: Ok' && return
		sleep 0.1
	done
	fail "the submitter didn't sync"
}
cuts() { curl -s "http://$HOST:9100/cut" | sed "s/^/[$(basename "$0" .sh)] /"; }
clean() {
	local old
	old=$(docker ps -aq --filter name=lab-)
	[ -z "$old" ] || docker rm -f -v $old >/dev/null
	systemctl stop lab-submitter lab-relay 2>/dev/null
	rm -rf "$HOME_DIR"
	: >/tmp/ids
}
finish() {
	clean
	[ -z "${FAILED:-}" ] || exit 1
	say ok
	exit 0
}
STARTED=$(date +%s)
