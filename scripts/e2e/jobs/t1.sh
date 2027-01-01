#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# Ids, two mounts of which one is read-only, and a scratch folder that the image has too.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
M=$HOME_DIR,/home/submitter/in:ro
rm -rf /home/submitter/in && mkdir -p /home/submitter/in && echo input >/home/submitter/in/a && chown -R submitter: /home/submitter/in
J='{"mounts": [{"target": "/data"}, {"target": "/baked", "readOnly": true}]}' up
J='{"mounts": [{"target": "/data"}, {"target": "/baked", "readOnly": true}]}' start sh -c '
	set -e
	[ "$(id -u):$(id -g)" = 1000:1000 ]
	[ "$(ls /baked)" = a ] && cp /baked/a /data/copy && echo "both mounts: ok"
	(echo x >/baked/new) 2>/dev/null || echo "read-only: ok"
	[ "$(stat -c "%a %u" /scratch)" = "1777 0" ] && [ -z "$(ls /scratch)" ] && echo t >/scratch/t && echo "scratch: ok"
	[ "$(stat -c %u:%g /data/copy)" = 1000:1000 ] && echo "owner: ok"
	ln /data/copy /data/hard 2>&1 | grep -q "not permitted" && echo "hard link refused: ok"
	[ "$(grep -c "^Cap.*0000000000000000" /proc/self/status)" = 5 ] && echo "no capabilities: ok"
	exit 7'
ended
logs | sed 's/^/  /'
[ "$(logs | grep -c ': ok$')" = 6 ] || fail "not all checks passed"
[ "$(status | jq .exitCode)" = 7 ] || fail "wrong exit code"
[ "$(cat $HOME_DIR/copy)" = input ] && [ "$(stat -c %U $HOME_DIR/copy)" = submitter ] || fail "the copy is wrong"
[ "$(ls /home/submitter/in)" = a ] || fail "the read-only folder changed"
remove
finish
