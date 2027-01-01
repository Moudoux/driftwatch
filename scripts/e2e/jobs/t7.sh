#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# nginx during a job: t7.sh reload|restart|kill. `restart` lets it finish, as `docker restart` does: it takes no new connections
# and waits for the open ones, until Docker kills it after 10 seconds.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
up
start sh -c 'driftwatch-lab write path=/data/big mib=512 passes=60 & w=$!; for n in 1 2 3 4; do driftwatch-lab names dir=/data seconds=22 worker=$n & p="$p $!"; done; for i in $p $w; do wait $i || bad=1; done; exit ${bad:-0}'
running
sleep 2
broken() { docker logs lab-control 2>&1 | grep -c "job $ID: a data stream ended"; }
workers() { docker top lab-nginx | grep -c 'worker process is shutting down'; }
at=$(broken) # mounting it has its own, which ends at once
s=$(ms)
case $1 in
reload)
	for _ in 1 2 3 4 5; do
		docker exec lab-nginx nginx -s reload 2>/dev/null || fail "nginx doesn't reload"
		sleep 1
	done
	say "5 reloads: $(($(broken) - at)) streams ended, $(workers) old workers go on"
	[ "$(broken)" = "$at" ] || fail "a reload shouldn't cut anything"
	;;
restart) docker restart lab-nginx >/dev/null ;;
kill) for _ in 1 2 3; do docker restart -t 0 lab-nginx >/dev/null && sleep 3; done ;;
esac
say "$1 took $(($(ms) - s)) ms"
is_running || fail "the job was over too early, so this tests less than it should"
ended
say "$(($(broken) - at)) streams ended, with the 4 at its end, slowest call: $(logs | grep -o 'slowest call.*' | sort -k3 -n | tail -1)"
[ "$(code)" = 0 ] && [ "$(logs | grep -c ' 0 errors')" = 4 ] || fail "false errors: $(logs | grep errors)"
driftwatch-lab verify-big path=$HOME_DIR/big mib=512 passes=60 || fail "wrong contents"
[ "$1" != reload ] || eventually 5 [ "$(workers)" = 0 ] || fail "old workers are still there: $(workers)"
finish
