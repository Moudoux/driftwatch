#!/bin/bash
# Files in memory and encrypted data: t16.sh plain|errors|stuck
# - `plain`: an encrypted input and results in memory while streams are cut. Nothing of either may be on this disk in plain text,
#   and the control, whose results are in a folder, has to be found there.
# - `errors`: a folder in memory that is too small, and a read function that fails.
# - `stuck`: a read function that never returns. The job goes on with its other files, and gets an error after a minute or two.
# shellcheck disable=SC2016 # the job's shell expands them
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
LAB=memory
MARKER=/run/lab/marker # a tmpfs
install -d -o submitter /run/lab
[ -z "$(swapon --noheadings)" ] || fail "this machine swaps"
begin() { # mode, the job's command
	systemctl stop $UNIT 2>/dev/null
	systemctl reset-failed $UNIT 2>/dev/null
	rm -rf "${HOME_DIR:?}"/*
	: >$OUT && : >$OUT.err && chown submitter: $OUT $OUT.err
	systemd-run -q --remain-after-exit --expand-environment=no --unit=$UNIT --uid=1000 --gid=1000 -p LimitNOFILE=1024 \
		-p StandardOutput=append:$OUT -p StandardError=append:$OUT.err \
		/usr/local/bin/driftwatch-lab memory key=/home/submitter/key on=worker image=localhost/lab:1 "mode=$1" dir=$HOME_DIR marker=$MARKER -- sh -c "$2"
	eventually 30 accepted || fail "the job wasn't accepted: $(tail -1 $OUT.err)"
	ID=$(job_id)
}
over() { # how it ends, and after how many seconds at most
	eventually "${2:-90}" is_over || fail "no end"
	say "$(last) $(tail -1 $OUT.err)"
	case "$(last)" in "exit $1"*) ;; *) fail "expected $1" ;; esac
	sleep 0.5
	is_clean || fail "left over: $(stuck)"
	logs | sed 's/^/  /'
	grep '^result' $OUT | sed 's/^/  /'
}
says() { grep -q -- "$1" $OUT || fail "it doesn't say: $1"; }
scan() {
	sync
	driftwatch-lab scan device=/dev/vda marker=$MARKER
}
case "$1" in
plain)
	# Only data streams: with the control stream too, that often, no job gets anywhere, also not one with a folder.
	up cut=150 data=1
	begin memory 'driftwatch-lab invert from=/in/secret to=/out/secret passes=12 && cp /in/small /out/small && ls -la /in && df --output=size,avail /out | tail -1'
	over "Done 0"
	cuts
	says "all data is right, and encrypted again"
	is=$(find $HOME_DIR -mindepth 1 -printf '%P\n' | sort | xargs)
	[ "$is" = "out result.enc secret.enc" ] || fail "other files: $is"
	is=$(scan)
	say "in memory: $is"
	[ "${is#*: }" = "the input 0 times, the results 0 times" ] || fail "plain text on the disk"
	begin disk 'driftwatch-lab invert from=/in/secret to=/out/secret'
	over "Done 0"
	is=$(scan)
	say "the control: $is"
	case "$is" in *" the results 0 times") fail "the scan finds nothing, so it proves nothing" ;; *"the input 0 times"*) ;; *) fail "the input is on the disk" ;; esac
	;;
errors)
	up
	# The program sees it, and if it doesn't look, the job still doesn't end well.
	begin full 'cp /in/secret /out/secret; echo "cp: $?"; df --output=size,avail /out | tail -1; cat /in/small >/out/small; echo "then: $?"; exit 0'
	over "Failed 0 WritesUnconfirmed"
	says "No space left on device"
	[ "$(sed -n 's/^results: \([0-9]*\) .*/\1/p' $OUT)" -le $((16 << 20)) ] || fail "more than the limit"
	begin fails 'head -c 20000000 /in/secret | md5sum; cat /in/secret >/dev/null; echo "cat: $?"; cat /in/small >/out/small && echo "the rest works"'
	over "Done 0"
	says "Input/output error"
	says "cat: 1"
	says "the rest works"
	;;
stuck)
	up
	begin stuck 's=$(date +%s); (cat /in/stuck >/dev/null; echo "cat: $? after $(($(date +%s) - s)) s") & sleep 2
		driftwatch-lab invert from=/in/secret to=/out/secret passes=3 && ls -la /in /out >/dev/null && echo "the others took $(($(date +%s) - s)) s"; wait'
	over "Done 0" 200
	says "Input/output error"
	says "cat: 1"
	[ "$(sed -n 's/^log the others took \([0-9]*\) s$/\1/p' $OUT)" -lt 20 ] || fail "the others waited for it"
	# A job that is killed while it waits, and a submitter that ends although the function doesn't.
	begin stuck 'cat /in/stuck'
	eventually 30 grep -q Running $OUT || fail "it never ran"
	sleep 2
	s=$(ms)
	systemctl kill $UNIT
	over Cancelled 30
	say "cancelled in $(($(ms) - s)) ms"
	;;
*) exit 2 ;;
esac
finish
