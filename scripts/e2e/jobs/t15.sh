#!/bin/bash
# shellcheck disable=SC2119 # `up` has options of its own
# Private images from a registry in this guest that wants a login, with made-up credentials: t15.sh [old]
# `old` needs a build from before logins at /usr/local/bin/driftwatch-before.
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
REGISTRY=registry:3.1.5@sha256:b16f50434f3fc0f545c4b340b166b0d80f229c027859729bff1407396d006586
WHO=made-up-user
# In no file here but the registry's own hash of it, and where the product puts it.
PASSWORD=made-up-$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')
WRONG=$PASSWORD-wrong
PRIVATE=localhost:5000/private/app
OLD=/usr/local/bin/driftwatch-before

registry() { # Docker takes a registry without TLS at localhost. At port 5001 it is open, to fill it.
	docker run -d --name lab-registry --network agent-net -p 127.0.0.1:5001:5000 "$REGISTRY" >/dev/null
	mkdir -p /root/run/registry
	echo "$WHO:$(openssl passwd -apr1 "$PASSWORD")" >/root/run/registry/users
	cat >/root/run/registry/nginx.conf <<'N'
events {}
http {
	log_format who '$remote_user $status $uri';
	access_log /dev/stdout who;
	server {
		listen 5000;
		client_max_body_size 0;
		location / {
			auth_basic lab;
			auth_basic_user_file /etc/nginx/users;
			proxy_set_header Host $http_host;
			proxy_pass http://lab-registry:5000;
		}
	}
}
N
	docker run -d --name lab-registry-front --network agent-net -p 127.0.0.1:5000:5000 \
		-v /root/run/registry/nginx.conf:/etc/nginx/nginx.conf:ro -v /root/run/registry/users:/etc/nginx/users:ro "$NGINX" >/dev/null
	eventually 20 curl -sf http://localhost:5001/v2/ || fail "there is no registry"
	for tag in 1 2 3; do
		printf 'FROM localhost/lab:1\nLABEL lab=%s\n' "$tag" | docker build -q -t "localhost:5001/private/app:$tag" - >/dev/null
		docker push -q "localhost:5001/private/app:$tag" >/dev/null || fail "can't fill the registry"
		docker rmi "localhost:5001/private/app:$tag" >/dev/null
	done
}
logins_body() { jq -n --arg u "$WHO" --arg p "$1" '{username: $u, password: $p}'; }
key() { # the ids of its logins. A new key, in the file that the submitter reads
	web POST /jobs/keys "$(jq -n --argjson at $(($(date +%s) + 86400)) --argjson l "$1" \
		'{name: "lab", expiresAt: $at, permissions: ({machines: ["worker"]} + if $l == [] then {} else {logins: $l} end)}')" |
		(umask 077 && jq -r .token >/home/submitter/key)
	chown submitter: /home/submitter/key
}
try() { # image, command… One job without files. Its output and what `dw` says are in SAID
	SAID=$(runuser -u submitter -- env DRIFTWATCH_JOB_KEY_FILE=/home/submitter/key timeout 90 dw run --on worker --network none "$@" 2>&1)
}
expect() { # what, text
	case "$SAID" in
	*"$2"*) say "$1: $(tail -1 <<<"$SAID")" ;;
	*) fail "$1: expected \"$2\", got: $SAID" ;;
	esac
	case "$SAID" in *made-up*) fail "$1: it quotes the login" ;; esac
}
there() { docker image inspect "$1" >/dev/null 2>&1; }
asked() { docker logs lab-registry-front 2>/dev/null | grep -c "^$1 200 .*/manifests/"; }

up
for tag in 1 2 3; do docker rmi "$PRIVATE:$tag" >/dev/null 2>&1; done
registry
say "image store: $(docker info -f '{{.Driver}} {{.DriverStatus}}')"

if [ "${1:-}" = old ]; then
	id=$(web POST /jobs/logins "$(logins_body "$PASSWORD" | jq '. + {scope: "localhost:5000/private"}')" | jq .id)
	key "[$id]"
	older=(-v "$OLD:/usr/local/bin/driftwatch:ro")
	docker rm -f -v lab-docker-jobs >/dev/null && docker_jobs "${older[@]}"
	eventually 20 accepts
	try "$PRIVATE:1" true
	expect "an older docker-jobs" "too old for that"
	try localhost/lab:1 echo "it runs"
	expect "it runs other jobs" "it runs"
	docker rm -f -v lab-docker-jobs lab-agent >/dev/null && docker_jobs && OLD_AGENT=$OLD agent
	eventually 20 accepts
	try "$PRIVATE:1" true
	expect "an older agent" "too old for that"
	try localhost/lab:1 echo "it runs"
	expect "it runs other jobs" "it runs"
	[ "$(asked "$WHO")" = 0 ] || fail "the login was used"
	# Driftwatch goes back, and the worker doesn't.
	docker rm -f -v lab-agent >/dev/null && agent
	docker rm -f -v lab-control lab-nginx >/dev/null && OLD_CONTROL=$OLD control && nginx lab-control
	eventually 30 accepts || fail "the machine isn't ready for an older Driftwatch"
	try localhost/lab:1 true
	expect "an older Driftwatch and a key with a login" "NotAllowed"
	key '[]'
	try localhost/lab:1 echo "it runs"
	expect "a key without one" "it runs"
	finish
fi

key '[]'
try "$PRIVATE:1" true
expect "nobody has a login" "imageNotFound"
id=$(web POST /jobs/logins "$(logins_body "$PASSWORD" | jq '. + {scope: "localhost:5000/private"}')" | jq .id)
try "$PRIVATE:1" true
expect "a key without the login" "needs a login"
there "$PRIVATE:1" && fail "the image is there already"
key "[$id]"
try "$PRIVATE:1" echo "it runs"
expect "a key with the login" "it runs"
[ "$(asked "$WHO")" -gt 0 ] || fail "the registry never saw the login"
there "$PRIVATE:1" || fail "the image isn't there"
key '[]'
try "$PRIVATE:1" true
expect "a key without it, and the image is there" "needs a login"
try localhost:5000/private2/app:1 true
expect "a path that only starts alike" "imageNotFound"

web PUT "/jobs/logins/$id" "$(logins_body "$WRONG")" >/dev/null
key "[$id]"
try "$PRIVATE:2" true
expect "a wrong login" "didn't take the login"
try "$PRIVATE:1" echo "it runs"
expect "a wrong login, and the image is there" "it runs"
case "$SAID" in *"using the image that is already here"*) ;; *) fail "it doesn't say so: $SAID" ;; esac
web PUT "/jobs/logins/$id" "$(logins_body "$PASSWORD")" >/dev/null
try "$PRIVATE:2" echo "it runs"
expect "replaced with the right one" "it runs"

say "where the login is"
for c in $(docker ps -a --filter name=lab- --format '{{.Names}}'); do
	docker logs "$c" 2>&1 | grep -q "$PASSWORD" && fail "in the log of $c"
	docker inspect "$c" | grep -q "$PASSWORD" && fail "in the settings of $c"
done
journalctl -u docker --no-pager | grep -q "$PASSWORD" && fail "in Docker's log"
web GET /jobs | grep -q "$PASSWORD" && fail "in the list of jobs"
web GET /jobs/logins | grep -q "$WHO" && fail "in the list of logins"
for table in $(sqlite3 /srv/control/driftwatch.db .tables); do
	n=$(sqlite3 /srv/control/driftwatch.db "SELECT * FROM $table" | grep -c "$PASSWORD")
	case "$table $n" in "registry_logins 1" | *" 0") ;; *) fail "$n times in $table" ;; esac
done

web DELETE "/jobs/logins/$id" >/dev/null
key '[]'
try "$PRIVATE:1" echo "it runs"
expect "after the login was deleted, any key runs what is there" "it runs"
try "$PRIVATE:3" true
expect "and nothing else" "imageNotFound"
for tag in 1 2; do docker rmi "$PRIVATE:$tag" >/dev/null 2>&1; done
finish
