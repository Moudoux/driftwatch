#!/bin/bash
# shellcheck disable=SC2016,SC2034 # the jobs' own variables; M, S and IMAGE are for lib.sh
# Jobs as the image's own user: a number, a name, none, and `nobody`. Who else gets to the files, and ids that can't exist.
# With REMAP=no for the VM, Docker doesn't shift ids.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
image() { # name, lines after FROM
	printf 'FROM localhost/lab:1\n%s\n' "$2" | docker build -q -t "localhost/lab-$1:1" - >/dev/null || fail "no image $1"
}
image none ''
image number 'USER 5678'
image name $'RUN useradd -u 1234 app && groupadd -g 2222 more && usermod -aG more app\nUSER app'
image nobody 'USER nobody'
image high 'USER 70000'
image highname $'RUN echo "big:x:70000:70000::/:/bin/sh" >>/etc/passwd\nUSER big'
image highgroup 'USER 1000:70000'
up
private() { # for the submitter only
	rm -rf "${HOME_DIR:?}"/* /home/submitter/in
	install -d -o submitter -g submitter -m 700 $HOME_DIR/closed /home/submitter/in
	echo secret | tee $HOME_DIR/closed/file /home/submitter/in/file >/dev/null
	chown submitter: $HOME_DIR/closed/file /home/submitter/in/file && chmod 600 $HOME_DIR/closed/file /home/submitter/in/file
}
JOB='
	set -e
	me=$(id -u):$(id -g)
	echo "ids $me"
	[ "$(cat /data/closed/file /in/file)" = "$(printf "secret\nsecret")" ] && echo "reads what only the submitter may: ok"
	echo "$me" >/data/new && mkdir /data/dir && echo x >/data/dir/file && mv /data/dir/file /data/dir/moved && echo "writes: ok"
	[ "$(stat -c %u:%g /data/new /data/closed/file | sort -u)" = "$me" ] && echo "owner: ok"
	chmod 600 /data/new && chown "$me" /data/new && ! chown 77 /data/new 2>/dev/null && echo "chown: ok"
	(echo x >/in/new) 2>/dev/null || echo "read-only: ok"
	echo t >/scratch/t && echo "scratch: ok"
	setpriv --reuid=4444 --clear-groups true 2>/dev/null || echo "switching to another user is refused: ok"'
for which in none:0:0 number:5678:0 name:1234:1234 nobody:65534:65534; do
	private
	IMAGE=localhost/lab-${which%%:*}:1 M=$HOME_DIR:/data,/home/submitter/in:/in:ro S="--user image" start sh -c "$JOB"
	ended
	say "image with user ${which%%:*}: $(logs | tr '\n' ';')"
	[ "$(logs | head -1)" = "ids ${which#*:}" ] && [ "$(logs | grep -c ': ok$')" = 7 ] || fail "not all checks passed"
	[ -z "$(find $HOME_DIR ! -user submitter -o ! -group submitter)" ] && [ "$(stat -c %a $HOME_DIR/new)" = 600 ] &&
		[ "$(cat $HOME_DIR/dir/moved)" = x ] || fail "the files aren't the submitter's: $(ls -lnR $HOME_DIR)"
	[ "$(ls /home/submitter/in)" = file ] || fail "the read-only folder changed"
done

IMAGE=localhost/lab-number:1 start id -u
ended
[ "$(logs)" = 1000 ] || fail "without --user image, it ran as $(logs)"

private
IMAGE=localhost/lab-name:1 S="--user image" start sh -c 'cat /data/closed/file; sleep 6'
running
eventually 10 grep -q secret $OUT || fail "the job can't read"
pid=$(docker inspect -f '{{.State.Pid}}' "driftwatch-job-$ID")
may_read() { nsenter -t "$pid" -m setpriv --reuid="$1" --regid="$1" --clear-groups cat /data/closed/file >/dev/null 2>&1; }
may_read $((SHIFT + 1234)) || fail "the job's own user is refused, so the next ones prove nothing"
for uid in $((SHIFT + 1235)) $((SHIFT + 65534)) 999; do
	may_read "$uid" && fail "uid $uid of the worker reads the files"
done
say "other users of the worker and the container are refused"
ended

for which in high highname highgroup; do
	IMAGE=localhost/lab-$which:1 S="--user image" start sh -c 'id -u; id -g; echo x >/data/new'
	if [ "$SHIFT" = 0 ]; then ended; else
		ended "failed (containerFailed)"
		case "$(last)" in *"has an id that doesn't exist"*) ;; *) fail "it doesn't say why" ;; esac
	fi
done
# The submitter itself has such an id.
install -d -o 70000 -g 70000 /srv/high && install -o 70000 -g 70000 -m 400 /home/submitter/key /srv/high/key
said=$(setpriv --reuid=70000 --regid=70000 --clear-groups env DRIFTWATCH_JOB_KEY_FILE=/srv/high/key \
	dw run --on worker --network none -v /srv/high:/data localhost/lab:1 id -u 2>&1)
code=$?
rm -rf /srv/high
say "submitter with uid 70000: $(tail -1 <<<"$said") [$code]"
if [ "$SHIFT" = 0 ]; then
	[ $code = 0 ] || fail "it has to work without a shift"
else
	case "$code $said" in "125 "*"user id 70000"*"--user image"*) ;; *) fail "it doesn't say why" ;; esac
fi
eventually 10 is_clean || fail "left over: $(stuck)"
finish
