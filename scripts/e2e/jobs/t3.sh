#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# Names change while streams are cut: t3.sh <seconds> <average ms between cuts> [submitter options] [front options]
# `one=1` for the front cuts single streams instead of all at once. `answers=0` for the submitter is the control: it has to
# show false errors, or the test finds nothing.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
up "cut=$2" ${4:-}
S=${3:-} start sh -c "for w in \$(seq 12); do driftwatch-lab names dir=/data seconds=$1 worker=\$w & p=\"\$p \$!\"; done; for i in \$p; do wait \$i || bad=1; done; exit \${bad:-0}"
ended none $(($1 + 60))
logs | grep -v ' 0 errors' | sort | uniq -c | sort -rn | head -5
say "$(logs | grep -c ' 0 errors') of 12 workers without errors, slowest call: $(logs | grep -o 'slowest call.*' | sort -k3 -n | tail -1)"
[ "$(logs | grep -c '[0-9] errors')" = 12 ] || fail "log lines were lost or came twice"
cuts
if [ "${3:-}" = answers=0 ]; then
	[ "$(code)" != 0 ] || fail "the control found nothing"
else
	[ "$(code)" = 0 ] || fail "false errors"
fi
finish
