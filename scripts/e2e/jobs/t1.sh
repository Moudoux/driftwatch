#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# A whole job: ids, two mounts of which one is read-only, a variable, and a scratch folder that the image has too.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
up
rm -rf /home/submitter/in && mkdir -p /home/submitter/in && echo input >/home/submitter/in/a && chown -R submitter: /home/submitter/in
M=$HOME_DIR:/data,/home/submitter/in:/baked:ro start sh -c '
	set -e
	[ "$(id -u):$(id -g)" = 1000:1000 ]
	[ "$(ls /baked)" = a ] && cp /baked/a /data/copy && echo "both mounts: ok"
	(echo x >/baked/new) 2>/dev/null || echo "read-only: ok"
	[ "$LAB" = "a value with spaces" ] && echo "variable: ok"
	[ "$(stat -c "%a %u" /scratch)" = "1777 0" ] && [ -z "$(ls /scratch)" ] && echo t >/scratch/t && echo "scratch: ok"
	[ "$(stat -c %u:%g /data/copy)" = 1000:1000 ] && echo "owner: ok"
	ln /data/copy /data/hard 2>&1 | grep -q "not permitted" && echo "hard link refused: ok"
	[ "$(grep -c "^Cap.*0000000000000000" /proc/self/status)" = 5 ] && echo "no capabilities: ok"
	exit 7'
ended
logs | sed 's/^/  /'
[ "$(logs | grep -c ': ok$')" = 7 ] || fail "not all checks passed"
[ "$(code)" = 7 ] || fail "wrong exit code"
[ "$(cat $HOME_DIR/copy)" = input ] && [ "$(stat -c %U $HOME_DIR/copy)" = submitter ] || fail "the copy is wrong"
[ "$(ls /home/submitter/in)" = a ] || fail "the read-only folder changed"

say "the submitter is in a container itself"
FILES=/srv/from-container
rm -rf $FILES && install -d -o 201000 -g 201000 $FILES && install -o 201000 -g 201000 -m 400 /home/submitter/key /root/run/key
docker run --rm --name lab-app -u 1000:1000 "${SAFE[@]}" -v $FILES:/files -v /root/run/key:/key:ro -e DRIFTWATCH_JOB_KEY_FILE=/key \
	localhost/lab:1 dw run --on worker --network none -v /files:/data localhost/lab:1 sh -c 'id -u && id -u >/data/id; exit 3' >/tmp/app 2>/tmp/app.err
code=$?
say "$(tail -1 /tmp/app.err) [$code]"
[ $code = 3 ] && [ "$(cat /tmp/app)" = 1000 ] && [ "$(cat $FILES/id)" = 1000 ] && [ "$(stat -c %u $FILES/id)" = 201000 ] || fail "it went wrong: $(cat /tmp/app.err)"
rm -rf $FILES /root/run/key
finish
