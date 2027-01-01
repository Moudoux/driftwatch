#!/bin/bash
# In the guest: the control server behind nginx, one agent at 172.30.0.10 with its docker-jobs, and `dw run` as the submitter
# (uid 1000). Everything is set up through the web UI's API. One test at a time.
# shellcheck disable=SC2034,SC2086,SC2120,SC2206 # used by the tests; paths, addresses and lists of options
AGENT=172.30.0.10
GUEST=$(ip -4 -o addr show scope global | grep -v docker | grep -v ' br-' | grep -o 'inet [0-9.]*' | head -1 | cut -d' ' -f2)
URL=https://logs.lab:9443
CERTS=/root/certs
NGINX=nginx:1.31.11-alpine@sha256:25a0ee122bb000ec1286aa01f6dd34c8e01fb1a2c730e723398c513093cdc2c8
OUT=/home/submitter/log # what the submitter writes to stdout, and with .err what it writes to stderr
HOME_DIR=/home/submitter/files
UNIT=lab-submitter # with another one, and another OUT, a second job can be submitted while the first is there
SAFE=(--read-only --cap-drop ALL --security-opt no-new-privileges)
# What `userns-remap` adds to the ids in containers, and the host's id of their user 1000.
SHIFT=$(docker info -f '{{.SecurityOptions}}' | grep -q name=userns && echo 200000 || echo 0)
U=$((SHIFT + 1000))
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
nginx() { # what is behind it
	sed "s/UPSTREAM/$1/" /root/nginx.conf >/root/run/nginx.conf
	docker run -d --name lab-nginx --network agent-net -p "$GUEST:9443:443" -u 1000:1000 "${SAFE[@]}" --tmpfs /tmp --tmpfs /var/cache/nginx:mode=1777 \
		-v /root/run/nginx.conf:/etc/nginx/nginx.conf:ro -v $CERTS/front:/certs:ro --entrypoint nginx $NGINX -g 'daemon off;' >/dev/null
}
front() { # cuts streams between nginx and the control server
	docker run -d --name lab-front --network agent-net -u 1000:1000 "${SAFE[@]}" localhost/lab:1 \
		driftwatch-lab front listen=0.0.0.0:8080 to=lab-control:8080 "$@" >/dev/null
}
control() { # more options for Docker. With OLD_CONTROL, this program instead of the image's
	docker run -d --name lab-control --network agent-net --userns host -u "$U:$DOCKER_GROUP" "${SAFE[@]}" \
		-v /srv/control:/data -v /var/run/docker.sock:/var/run/docker.sock:ro -v $CERTS/ca.pem:/ca.pem:ro \
		-e DRIFTWATCH_MODE=control -e DRIFTWATCH_PUBLIC_URL=$URL -e DRIFTWATCH_DATA_DIR=/data -e DRIFTWATCH_HTTP_LISTEN=0.0.0.0:8080 \
		-e DRIFTWATCH_LOCAL=true -e DRIFTWATCH_LOCAL_DOCKER=unix:///var/run/docker.sock -e DRIFTWATCH_OIDC_CA_FILE=/ca.pem \
		-e DRIFTWATCH_LOG=info,driftwatch=debug ${OLD_CONTROL:+-v $OLD_CONTROL:/usr/local/bin/driftwatch:ro} "$@" localhost/lab:1 driftwatch >/dev/null
}
docker_jobs() { # more options for Docker
	docker run -d --name lab-docker-jobs --network none --userns host -u "$U:$DOCKER_GROUP" "${SAFE[@]}" \
		-v /var/run/docker.sock:/var/run/docker.sock -v /srv/docker-jobs:/run/docker-jobs \
		-e DRIFTWATCH_MODE=docker-jobs -e DRIFTWATCH_JOBS_DOCKER=/run/docker-jobs/jobs.sock \
		-e DRIFTWATCH_JOBS_ADDRESS=$AGENT "$@" localhost/lab:1 driftwatch >/dev/null
}
docker_api() {
	docker run -d --init --name lab-docker-api --network agent-net --userns host -u "$U:$DOCKER_GROUP" "${SAFE[@]}" \
		-v /var/run/docker.sock:/var/run/docker.sock:ro localhost/lab:1 \
		driftwatch-lab docker-api listen=0.0.0.0:2375 socket=/var/run/docker.sock >/dev/null
}
agent() { # more options for Docker. With PUBLISH, also at that port of the guest, and OLD_AGENT as OLD_CONTROL. Not with `--userns host`: it has to have the ids that jobs have.
	docker run -d --name lab-agent --network agent-net --ip $AGENT ${PUBLISH:+-p $PUBLISH:7443} -u 1000:1000 "${SAFE[@]}" -v /srv/docker-jobs:/run/docker-jobs \
		-e DRIFTWATCH_MODE=agent -e DRIFTWATCH_DOCKER=tcp://lab-docker-api:2375 -e DRIFTWATCH_JOBS_DOCKER=/run/docker-jobs/jobs.sock -e DRIFTWATCH_JOBS_ADDRESS=$AGENT \
		-e DRIFTWATCH_LOG=info,driftwatch=debug --env-file /root/agent.env ${OLD_AGENT:+-v $OLD_AGENT:/usr/local/bin/driftwatch:ro} "$@" localhost/lab:1 driftwatch >/dev/null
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
up() { # options for the front, which is only there if there are some
	clean
	install -d -o $U -g $U -m 700 /srv/control
	mkdir -p $HOME_DIR && chown submitter: $HOME_DIR
	docker_jobs
	docker_api
	control
	if [ -n "${1:-}" ]; then front "$@" && nginx lab-front; else nginx lab-control; fi
	eventually 20 curl -sf --cacert $CERTS/ca.pem --resolve "logs.lab:9443:$GUEST" $URL/ || fail "Driftwatch doesn't answer: $(docker logs lab-nginx 2>&1 | tail -2)"
	[ -z "${FAILED:-}" ] || finish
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
	[ -z "${FAILED:-}" ] || finish
}
start() { # the job's command; its mounts in M, other options in S, another image in IMAGE. With LAB, driftwatch-lab is the submitter, with these options
	local m by mounts=${M:-$HOME_DIR:/data}
	systemctl stop $UNIT 2>/dev/null
	systemctl reset-failed $UNIT 2>/dev/null
	: >$OUT && : >$OUT.err && chown submitter: $OUT $OUT.err
	if [ -n "${LAB:-}" ]; then
		by=(driftwatch-lab submit key=/home/submitter/key on=worker image=localhost/lab:1 "mounts=$mounts" scratch=/scratch $LAB --)
	else
		by=(dw run --on worker --network none --scratch /scratch -e LAB ${S:-})
		for m in ${mounts//,/ }; do by+=(-v "$m"); done
		by+=("${IMAGE:-localhost/lab:1}")
	fi
	systemd-run -q --remain-after-exit --expand-environment=no --unit=$UNIT --uid=1000 --gid=1000 -p LimitNOFILE=1024 \
		-p StandardOutput=append:$OUT -p StandardError=append:$OUT.err --setenv=DRIFTWATCH_JOB_KEY_FILE=/home/submitter/key \
		--setenv="LAB=a value with spaces" ${WRAP:-} "/usr/local/bin/${by[0]}" "${by[@]:1}" "$@"
	eventually 30 accepted || fail "the job wasn't accepted: $(tail -1 $OUT.err)"
	ID=$(job_id)
}
job_id() { sed -n 's/^\(dw: \)\?job \([0-9a-f]*\)$/\2/p' $OUT $OUT.err; }
accepted() { [ -n "$(job_id)" ]; }
# what the web UI gets: the job as it is listed, and the events of its log
job() { web GET /jobs | jq -c --arg id "$ID" '((.open // []) + .ended)[] | select(.id == $id)'; }
stored() { web GET "/jobs/$ID/log" | sed -n 's/^data: \(\[.*\)/\1/p' | jq -c '.[]'; }
logs() { if [ -n "${LAB:-}" ]; then sed -n 's/^log //p' $OUT; else cat $OUT; fi; }
is_running() { [ "$(docker inspect -f '{{.State.Status}}' "driftwatch-job-$ID")" = running ]; }
running() {
	eventually 60 is_running || fail "it never ran: $(grep '^dw: ' $OUT.err | tail -1)"
	docker ps -aq --no-trunc --filter "name=driftwatch-job-$ID" >/tmp/ids
}
code() { # the submitter's exit code, which is the container's if all is well
	if [ -n "${LAB:-}" ]; then sed -n 's/^exit [A-Za-z]* \([^ ]*\).*/\1/p' $OUT; else systemctl show -P ExecMainStatus lab-submitter; fi
}
is_over() { [ "$(systemctl show -P SubState lab-submitter)" != running ]; }
last() { if [ -n "${LAB:-}" ]; then grep '^exit ' $OUT; else grep '^dw: ' $OUT.err | tail -1; fi; }
ended() { # waits for the end: `done`, or what is given, such as `cancelled` or `failed (timeout)`. Then nothing may be left.
	eventually "${2:-90}" is_over || fail "no end after ${2:-90} s: $(last)"
	say "$(last) [$(code)]"
	case "$(last)" in
	"dw: ${1:-done}"* | "exit ${LAB:+Done}"*) ;;
	*) fail "expected ${1:-done}" ;;
	esac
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
	systemctl stop 'lab-submitter*' 2>/dev/null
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
