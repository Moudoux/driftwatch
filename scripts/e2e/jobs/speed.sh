#!/bin/bash
# shellcheck disable=SC2086,SC2119 # paths and addresses without spaces; `up` has options of its own
# The speed of one large file, and of the prototype behind the same TLS, by turns: speed.sh <runs>
# shellcheck source=scripts/e2e/jobs/lib.sh
. /root/lib.sh
mib=2048
HOST=172.30.0.1
product() {
	up
	start sh -c "driftwatch-lab write path=/data/big mib=$mib && driftwatch-lab small dir=/data count=2000"
	ended >/dev/null
	logs | sed 's/^/product: /'
}
relay() { # stands in for Driftwatch
	systemd-run -q --collect --unit=lab-relay driftwatch-lab relay tls=$HOST:9443 plain=$HOST:9100 \
		cert=$CERTS/relay.pem key=$CERTS/relay-key.pem
}
prototype() {
	clean
	mkdir -p $HOME_DIR && chown submitter: $HOME_DIR
	relay
	local o=nconnect=4,rsize=1048576,wsize=1048576,acregmin=1,acregmax=5,acdirmin=1,acdirmax=5,hard,nolock,nosuid,nodev,noresvport,nfsvers=3,proto=tcp,mountproto=tcp
	docker run -d --name lab-agent --network agent-net --ip $AGENT "${SAFE[@]}" -v $CERTS/ca.pem:/ca.pem:ro localhost/lab:1 \
		jobs-proto agent ip=$AGENT control=$AGENT:7000 server=$HOST:9443 name=relay.lab ca=/ca.pem >/dev/null
	systemd-run -q --collect --unit=lab-submitter --uid=1000 --gid=1000 jobs-proto serve dir=$HOME_DIR export=/secret job=proto server=$HOST:9100 override=1
	sleep 1
	timeout 2 bash -c "exec 9<>/dev/tcp/$AGENT/7000 && echo 'live 20490 proto' >&9 && read -r _ <&9"
	docker volume create lab-files -o type=nfs -o device=:/secret -o "o=addr=$AGENT,port=20490,mountport=20490,$o" >/dev/null
	docker run --rm --name lab-job --network none -u 1000:1000 "${SAFE[@]}" --mount type=volume,src=lab-files,dst=/data,volume-nocopy localhost/lab:1 \
		sh -c "driftwatch-lab write path=/data/big mib=$mib && driftwatch-lab small dir=/data count=2000" | sed 's/^/prototype: /'
	docker volume rm lab-files >/dev/null
	systemctl stop lab-relay
}
for _ in $(seq "$1"); do
	product
	[ ! -f /usr/local/bin/jobs-proto ] || prototype
done 2>&1 | grep -E 'write|read|FAILED'
clean
