#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# Every log line arrives once and in order, also if a job writes fast while streams are cut: t5.sh <lines> <average ms between
# cuts>. They come in bursts and to stdout and stderr at once, so that many have nearly the same time.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
up "cut=$2"
start bash -c "n=0; while [ \$n -lt $1 ]; do seq \$((n + 1)) \$((n + 200)) & seq \$((n + 1)) \$((n + 200)) >&2; wait; n=\$((n + 200)); sleep 0.02; done"
ended
# Control streams are cut as often, each time.
cuts
seq "$1" >/tmp/expected
grep -v '^dw: ' $OUT.err >/tmp/err
for got in $OUT /tmp/err; do
	say "$(wc -l <$got) of $1 lines, $(sort -n $got | uniq -d | wc -l) of them twice"
	cmp $got /tmp/expected || fail "the log isn't right: $(diff /tmp/expected $got | grep '^[<>]' | head -3 | tr '\n' ' ')"
done
grep 'log lines are missing' $OUT.err && fail "dw was too slow"
finish
