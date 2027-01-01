#!/bin/bash
# shellcheck disable=SC2015,SC2016 # what is in single quotes is for the guest
# A job turns its machine on, with a stand-in button that really switches the worker's VM: a press while it runs shuts it down.
# Runs here, with two VMs: CONTROL (default: c) has Driftwatch and `dw`, WORKER (default: w) has the agent.
#   power.sh up           sets everything up, and has to run first
#   power.sh off          turned off in the web UI: a job turns it on, and Driftwatch restarts meanwhile
#   power.sh agent        only the agent is away: nothing is pressed
#   power.sh away         it turned itself off: nothing is pressed for 10 minutes, so this takes 11
#   power.sh after        turned off 10 minutes after its job, with a restart of Driftwatch in between, and on again for a job that comes
#                         while it shuts down. This takes 15 minutes
#   power.sh down         removes the button and its network. The VMs are for `vm.sh down`
set -u
cd "$(dirname "$0")" || exit 1
CONTROL=${CONTROL-c} WORKER=${WORKER-w}
N=${N-1} # another number for another pair of VMs at the same time
NET=driftwatch-jobs-power-$N BUTTON=driftwatch-jobs-button-$N
C=10.99.$N.11 W=10.99.$N.12 B=10.99.$N.13
what=${1:-}
box() { echo "driftwatch-jobs-lab-$1"; }
say() { echo "[power $what] $((SECONDS / 60)):$(printf %02d $((SECONDS % 60))) $*"; }
on() { (echo '. /root/lib.sh; {' && cat && echo '} </dev/null') | VM=$1 ./vm.sh ssh "bash -s -- $(printf '%q ' "${@:2}")"; }
fail() {
	say "FAILED: $*"
	on "$CONTROL" <<<'tail -3 $OUT.err; docker logs lab-control 2>&1 | grep -v DEBUG | tail -8; systemctl stop lab-submitter'
	exit 1
}
eventually() { # seconds, command…
	local end=$((SECONDS + $1))
	shift
	until "$@" >/dev/null 2>&1; do
		[ $SECONDS -lt $end ] || return 1
		sleep 0.5
	done
}
is_on() { [ "$(docker inspect -f '{{.State.Running}}' "$(box "$WORKER")")" = true ]; }
is_off() { ! is_on; }
presses() { docker logs "$BUTTON" 2>/dev/null | grep -c '^/'; }
# What a mainboard does with its button.
switch() {
	docker logs -f --since "$(date +%s)" "$BUTTON" 2>/dev/null | while read -r press; do
		case "$press" in
		/press) if is_on; then VM=$WORKER ./vm.sh ssh 'systemctl poweroff' </dev/null; else VM=$WORKER ./vm.sh on; fi ;;
		/force-off) docker kill "$(box "$WORKER")" >/dev/null ;;
		esac
	done
}
machine() { on "$CONTROL" <<<'web GET /machines | jq -r ".[] | select(.id == \"worker\") | \"\(.online) \(.power.phase)\""'; }
machine_is() { [ "$(machine)" = "$1" ]; }
job_says() { on "$CONTROL" "$1" <<<'web GET /jobs | jq -e --arg t "$1" ".open[0] | .detail // \"\" | contains(\$t)"'; }
turn_off() { on "$CONTROL" "$1" <<<'web PUT /machines/worker/jobs "{\"turnOff\": $1}" >/dev/null'; }
# In how many seconds it is turned off. Nothing if it isn't.
off_in() { on "$CONTROL" <<<'web GET /jobs/turn-off | jq -r ".[] | select(.machine == \"worker\" and .at != null) | .at - (now | floor)"'; }
has_plan() { [ -n "$(off_in)" ]; }
submit() { on "$CONTROL" <<<'S="--start-within 30m" start sh -c "echo it works"; [ -z "${FAILED:-}" ]' || fail "no job"; }
ends_well() {
	on "$CONTROL" <<<'eventually 90 is_over; grep "^dw: " $OUT.err; [ "$(last)" = "dw: done" ] && [ "$(logs)" = "it works" ]' || fail "the job didn't end well"
}

case "$what" in
up)
	docker network inspect "$NET" >/dev/null 2>&1 || docker network create --subnet "10.99.$N.0/24" "$NET" >/dev/null
	docker network connect --ip "$C" "$NET" "$(box "$CONTROL")" 2>/dev/null
	docker network connect --ip "$W" "$NET" "$(box "$WORKER")" 2>/dev/null
	docker rm -f "$BUTTON" >/dev/null 2>&1
	password=$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
	docker run -d --init --name "$BUTTON" --network "$NET" --ip "$B" -v "$PWD/../powerbutton.mjs:/button.mjs:ro" node:24-alpine \
		node /button.mjs 9500 "$password" 0.0.0.0 >/dev/null
	on "$WORKER" <<<'clean; docker_jobs; docker_api; docker update --restart unless-stopped lab-docker-jobs lab-docker-api >/dev/null'
	on "$CONTROL" "$C:9443" "$W" "$B:9500" "$password" <<'G' || fail "Driftwatch didn't start"
clean
install -d -o 201000 -g 201000 -m 700 /srv/control
mkdir -p $HOME_DIR && chown submitter: $HOME_DIR
control
nginx lab-control
eventually 20 curl -sf --cacert $CERTS/ca.pem --resolve "logs.lab:9443:$GUEST" $URL/ || exit 1
sign_in
web POST /agents "$(jq -n --arg a "$2" '{name: "Worker", address: $a}')" | (umask 077 && jq -r .snippet.env | grep '^DRIFTWATCH_' >/root/agent.env)
web PUT /jobs/lan "$(jq -n --arg a "$1" '{address: $a}')" || exit 1
web POST /jobs/keys "$(jq -n --argjson at $(($(date +%s) + 86400)) '{name: "lab", expiresAt: $at, permissions: {machines: ["worker"]}}')" |
	(umask 077 && jq -r .token >/home/submitter/key)
chown submitter: /home/submitter/key
web PUT /machines/worker/power "$(jq -n --arg a "$3" --arg p "$4" '{kind: "powerButton", address: $a, username: "power", password: $p}')" || exit 1
web PUT /machines/worker/jobs '{"accepts": true, "turnOn": true}' || exit 1
G
	# The agent's own throwaway key, from one guest to the other.
	VM=$CONTROL ./vm.sh ssh 'cat /root/agent.env' | VM=$WORKER ./vm.sh ssh 'umask 077 && cat >/root/agent.env'
	on "$WORKER" <<<'PUBLISH=7443 agent; docker update --restart unless-stopped lab-agent >/dev/null'
	eventually 30 machine_is "true null" || fail "the worker isn't there: $(machine)"
	[ "$(presses)" = 0 ] || fail "pressed"
	echo
	say ok
	exit
	;;
down)
	docker rm -f "$BUTTON" >/dev/null
	docker network disconnect -f "$NET" "$(box "$CONTROL")" 2>/dev/null
	docker network disconnect -f "$NET" "$(box "$WORKER")" 2>/dev/null
	docker network rm "$NET" >/dev/null
	exit
	;;
esac

switch &
trap 'pkill -P $! 2>/dev/null; kill $! 2>/dev/null' EXIT
before=$(presses)
count() { [ "$(($(presses) - before))" = "$1" ] || fail "$(($(presses) - before)) presses, not $1"; }
case "$what" in
off)
	on "$CONTROL" <<<'web POST /machines/worker/power/action "{\"action\": \"off\"}" >/dev/null' || fail "not turned off"
	eventually 60 is_off || fail "it is still on"
	eventually 30 machine_is "false off" || fail "nobody saw it: $(machine)"
	say "off"
	count 1
	submit
	eventually 60 job_says "turned on for a job" || fail "the job doesn't say that the machine starts"
	say "pressed"
	is_on || fail "the button did nothing"
	on "$CONTROL" <<<'docker restart -t 1 lab-control >/dev/null'
	eventually 60 machine_is "true null" || fail "the worker isn't there: $(machine)"
	say "the machine is there"
	ends_well
	is_on || fail "it was shut down"
	count 2
	;;
agent)
	on "$WORKER" <<<'docker stop -t 1 lab-agent >/dev/null'
	eventually 30 machine_is "false null" || fail "it is still there"
	submit
	sleep 30
	say "$(on "$CONTROL" <<<'web GET /jobs | jq -r ".open[0] | .state, .detail"' | tr '\n' ' ')"
	is_on || fail "it was shut down"
	count 0
	on "$WORKER" <<<'docker start lab-agent >/dev/null'
	ends_well
	count 0
	;;
away)
	VM=$WORKER ./vm.sh ssh 'systemctl poweroff'
	eventually 60 is_off || fail "it is still on"
	start=$SECONDS
	submit
	eventually 60 job_says "once it has been away for 10 minutes" || fail "it doesn't say why it waits"
	say "waits"
	eventually 660 is_on || fail "it was never turned on"
	waited=$((SECONDS - start))
	say "turned on after $waited s"
	[ "$waited" -ge 590 ] || fail "too early"
	ends_well
	is_on || fail "it was shut down"
	count 1
	;;
after)
	turn_off true || fail "no such switch"
	on "$CONTROL" <<<'web POST /machines/worker/power/action "{\"action\": \"off\"}" >/dev/null' || fail "not turned off"
	eventually 60 is_off || fail "it is still on"
	submit
	eventually 90 machine_is "true null" || fail "the worker isn't there: $(machine)"
	ends_well
	count 2
	eventually 45 has_plan || fail "nobody says that it is turned off"
	say "the job is over, and the machine is turned off in $(off_in) s"
	sleep 60
	on "$CONTROL" <<<'docker restart -t 1 lab-control >/dev/null'
	start=$SECONDS
	eventually 60 has_plan || fail "the restart has made it forget"
	say "Driftwatch has restarted: in $(off_in) s"
	eventually 700 machine_is "true stopping" || fail "it was never turned off: $(machine)"
	waited=$((SECONDS - start))
	say "turned off $waited s after the restart"
	[ "$waited" -ge 590 ] || fail "too early"
	submit
	eventually 20 job_says "is shutting down, and is turned on after that" || fail "the job doesn't say why it waits"
	count 3
	eventually 90 is_off || fail "it is still on"
	eventually 90 is_on || fail "it wasn't turned on again"
	say "on again for the job that came too late"
	ends_well
	is_on || fail "it was shut down"
	count 4
	turn_off false
	;;
*) exit 2 ;;
esac
say ok
