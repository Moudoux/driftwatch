#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# Files created read-only, more of them open at once than the library keeps descriptors (256): t8.sh <mode>
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
up
start bash -c "
	bad=0; umask 0
	for i in \$(seq 400); do exec {fd[i]}>/data/f\$i; chmod $1 /data/f\$i; done
	for i in \$(seq 400); do echo data >&\${fd[i]} || bad=\$((bad + 1)); done
	for i in \$(seq 400); do exec {fd[i]}>&- || bad=\$((bad + 1)); done
	echo \"mode $1: the shell saw \$bad errors\"; exit \$((bad > 0))"
ended
logs
[ "$(status | jq .exitCode)" = 0 ] || fail "errors"
[ "$(find $HOME_DIR -type f -size 5c -perm "$1" | wc -l)" = 400 ] || fail "some of the 400 files are wrong"
remove
finish
