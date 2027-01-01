#!/bin/bash
# What stays of a job: its stored log is the end of what the submitter got, also if it is too long, if the container still writes
# when the job is cancelled, and if Driftwatch or the agent is away at the end. `t11.sh long`, `cancel`, `away` and `short` are its parts.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
# o or e
text() { jq -r --arg s "$1" 'select(.k == "l" and .s == $s) | .m' /tmp/stored; }
# startCut and endMissing
has() {
	stored >/tmp/stored
	say "log: $(job | jq -c .log), $(wc -l </tmp/stored) events"
	[ "$(job | jq -c '[.log.startCut, .log.endMissing]')" = "[$1,$2]" ] || fail "expected startCut $1 and endMissing $2"
	[ "$(job | jq .log.bytes)" -le 1048576 ] || fail "it is too long"
}
# the stored lines of each stream are the last ones that dw wrote
same() {
	local s from n
	for s in o e; do
		text $s >/tmp/lines
		from=$OUT
		[ $s = o ] || from=$OUT.err
		n=$(wc -l </tmp/lines)
		grep -v '^dw: ' "$from" | tail -n "$n" | cmp -s - /tmp/lines || fail "the $n stored lines of $s aren't the last ones"
	done
}
long() {
	say "a log that is too long, with one line that Docker splits"
	# shellcheck disable=SC2016
	start sh -c 'seq -f "out %.0f" 1 60000; seq -f "err %.0f" 1 60000 >&2; head -c 40000 /dev/zero | tr "\0" x; echo; echo last; exit 3'
	ended
	[ "$(code)" = 3 ] || fail "wrong exit code"
	has true false
	same
	[ "$(text o | tail -1)" = last ] || fail "the last line isn't there"
	[ "$(job | jq .log.bytes)" -gt 1000000 ] || fail "there was room for more"
}
cancel() {
	say "cancelled in the web UI while it writes as fast as it can"
	# shellcheck disable=SC2016
	start sh -c 'i=0; while :; do i=$((i + 1)); echo "tick $i"; done'
	running
	sleep 2
	at=$(ms)
	web POST "/jobs/$ID/cancel" >/dev/null || fail "it can't be cancelled"
	eventually 20 is_over
	say "over after $(($(ms) - at)) ms"
	ended cancelled
	has true false
	text o | sed 's/^tick //' | awk 'NR > 1 && $1 != last + 1 { bad = 1 } { last = $1 } END { print NR " lines, up to " last; exit bad }' || fail "there are gaps"
}
away() {
	say "Driftwatch is away when the container ends"
	start sh -c 'echo first; sleep 4; echo last'
	running
	docker kill lab-control >/dev/null
	sleep 6
	docker start lab-control >/dev/null
	ended
	has false false
	same
	[ "$(text o | tr '\n' ' ')" = "first last " ] || fail "wrong lines"

	say "the agent is away when the container ends"
	start sh -c 'echo first; sleep 4; echo last'
	running
	docker kill lab-agent >/dev/null
	sleep 6
	docker start lab-agent >/dev/null
	ended
	has false false
	same
}
short() {
	say "how long a job takes that only says something"
	for n in 1 2 3; do
		at=$(ms)
		start echo "hello $n"
		eventually 20 is_over
		say "$(last): $(($(ms) - at)) ms"
	done
	ended
	has false false
}
up
for part in "${@:-all}"; do
	case "$part" in
	all) long && cancel && away && short ;;
	long | cancel | away | short) "$part" ;;
	*) fail "there is no part $part" ;;
	esac
done
finish
