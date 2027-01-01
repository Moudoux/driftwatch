#!/bin/bash
# In the guest: the image, certificates, the agent's network with a fixed address, and the jobs' network.
set -eu
# The host's id of the user 1000 in a container: shifted, or not with REMAP=no.
U=$(docker info -f '{{.SecurityOptions}}' | grep -q name=userns && echo 201000 || echo 1000)
mkdir -p /root/image /root/certs
cp /usr/local/bin/{driftwatch,driftwatch-lab,dw} /root/image/
[ ! -f /usr/local/bin/jobs-proto ] || cp /usr/local/bin/jobs-proto /root/image/
# /scratch is in the image, with another mode than the keeper gives it.
cat >/root/image/Dockerfile <<'D'
FROM debian:13-slim
RUN mkdir -m 755 /baked /scratch && echo "from the image" | tee /baked/file /scratch/file >/dev/null
COPY * /usr/local/bin/
VOLUME /anonymous
D
docker build -q -t localhost/lab:1 /root/image
docker pull -q "$(sed -n 's/^NGINX=//p' /root/lib.sh)"
docker network inspect agent-net >/dev/null 2>&1 || docker network create --subnet 172.30.0.0/24 agent-net
docker network inspect driftwatch-jobs >/dev/null 2>&1 || docker network create -o com.docker.network.bridge.enable_icc=false driftwatch-jobs
# The agent's user is 1000 in its container, $U here. docker-jobs runs as the same one, without the user namespace.
install -d -o "$U" -g "$U" -m 700 /srv/docker-jobs
mkdir -p /root/run
cd /root/certs
[ ! -f ca.pem ] || exit 0
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 30 -subj /CN=lab-ca -keyout ca-key.pem -out ca.pem 2>/dev/null
issue() { # name, DNS name, usage
	openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "/CN=$1" -keyout "$1-key.pem" -out "$1.csr" 2>/dev/null
	openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca-key.pem -days 30 -out "$1.pem" -extfile <(
		printf 'basicConstraints=critical,CA:FALSE\nsubjectAltName=DNS:%s\nextendedKeyUsage=%s\n' "$2" "$3"
	) 2>/dev/null
}
issue agent lab.agent.driftwatch serverAuth
issue control control.driftwatch clientAuth
issue relay relay.lab serverAuth
issue front logs.lab serverAuth
# nginx is uid 1000 in its container.
install -d -o "$U" -g "$U" -m 700 front
install -o "$U" -g "$U" -m 400 front.pem front-key.pem front/
