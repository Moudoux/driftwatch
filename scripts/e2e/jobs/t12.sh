#!/bin/bash
# Limits of the machine, and what Docker and the job's cgroup really got.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
limits() { web PUT /machines/worker/jobs "{\"limits\": $1}" >/dev/null || fail "the limits weren't saved"; }
got() { docker inspect -f '{{.HostConfig.NanoCpus}} {{.HostConfig.Memory}}' "driftwatch-job-$ID"; }
inside() { docker exec "driftwatch-job-$ID" cat /sys/fs/cgroup/cpu.max /sys/fs/cgroup/memory.max | tr '\n' ' '; }
expect() { # what, is, should be
	if [ "$2" = "$3" ]; then say "$1: $2"; else fail "$1: $2, not $3"; fi
}
asks() { # options of dw: what it says without a job
	systemd-run -q --wait --pipe --uid=1000 --gid=1000 --setenv=DRIFTWATCH_JOB_KEY_FILE=/home/submitter/key \
		/usr/local/bin/dw run --on worker "$@" localhost/lab:1 true 2>&1
}
cancel() { web POST "/jobs/$ID/cancel" >/dev/null && ended cancelled; }

up
all=$(docker info -f '{{.NCPU}} {{.MemTotal}}')
# As docker-jobs counts it.
# shellcheck disable=SC2017
usual="$((${all% *} * 1000000000)) $((${all#* } / 10 * 8))"
start sleep 60
running
expect "without limits" "$(got)" "$usual"
cancel
limits '{"cpus": 99, "memoryMb": 999999, "timeout": 999999}'
start sleep 60
running
expect "limits above what the machine has" "$(got)" "$usual"
cancel

limits '{"cpus": 1.5, "memoryMb": 512, "timeout": 12}'
start sleep 60
running
expect "with limits" "$(got)" "1500000000 536870912"
expect "in the container" "$(inside)" "150000 100000 536870912 "
expect "in the web UI" "$(job | jq -c '[.cpus, .memoryMb, .timeout]')" "[1.5,512,12]"
# The run time stays, also if both forget everything and the limit is gone.
limits '{}'
docker restart lab-control lab-agent >/dev/null
ended "failed (timeout)" 60

limits '{"cpus": 1.5, "memoryMb": 512, "timeout": 12}'
for more in "--cpus 1.6" "--memory 513m" "--timeout 13s"; do
	# shellcheck disable=SC2086 # two words
	said=$(asks $more)
	code=$?
	case "$said" in
	*"the machine allows at most"*) say "$more: $said [$code]" ;;
	*) fail "$more wasn't refused: $said" ;;
	esac
done
# shellcheck disable=SC2034 # used by start
S="--cpus 1.5 --memory 512m --timeout 12s"
start true
ended
finish
