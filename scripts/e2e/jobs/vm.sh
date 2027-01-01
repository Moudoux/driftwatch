#!/bin/sh
# The virtual machine for the jobs tests, in a rootless container with KVM. Its files are in target/e2e/jobs-vm, or in VM_DIR:
# in a folder in memory, its disk of a few GB doesn't wear out an SSD.
#   vm.sh up | down | on | ssh [command…] | put <file> <path in the guest> | open <port>
# `open` runs until it is stopped, and has Driftwatch in the guest at that port of 127.0.0.1, for a browser.
# With REMAP=no, `up` makes one whose Docker doesn't shift the ids of containers.
# With VM=<name> it is another one, so that tests can run at the same time. Each has 6 cores and 6 GB.
# Driftwatch in one VM can be reached from another, at port 9443 of its container, and an agent at 7443. Nothing is published on this machine.
set -eu
[ "$1" != put ] || file=$(realpath "$2")
cd "$(dirname "$0")"
vm=${VM_DIR:-$(realpath ../../..)/target/e2e/jobs-vm}
which=${VM:+-$VM}
name=driftwatch-jobs-lab$which
opts='-i /vm/key -p 2222 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=5'
case "$1" in
up)
	docker build -q -t driftwatch-jobs-lab . >/dev/null
	here=$PWD
	mkdir -p "$vm" && cd "$vm"
	image=debian-13-generic-amd64.qcow2
	[ -f "$image" ] || curl -fL --no-progress-meter -o "$image" "https://cloud.debian.org/images/cloud/trixie/latest/$image"
	[ -f key ] || ssh-keygen -q -t ed25519 -N '' -C lab -f key
	rm -f "seed$which.img" "disk$which.qcow2"
	sed "s|@KEY@|$(cat key.pub)|" "$here/user-data" >user-data
	[ "${REMAP:-}" != no ] || sed -i 's/, "userns-remap": "containers"//' user-data
	printf 'instance-id: lab-%s\nlocal-hostname: lab\n' "$(date +%s)" >meta-data
	truncate -s 1M "seed$which.img"
	mkfs.vfat -n CIDATA "seed$which.img" >/dev/null
	mcopy -i "seed$which.img" user-data meta-data ::
	docker rm -f "$name" >/dev/null 2>&1 || true
	docker run -d --name "$name" --device /dev/kvm -v "$vm:/vm" driftwatch-jobs-lab sh -c "
		{ [ -f /vm/disk$which.qcow2 ] || qemu-img create -q -f qcow2 -b $image -F qcow2 /vm/disk$which.qcow2 24G; } &&
		exec qemu-system-x86_64 -enable-kvm -cpu host -smp 6 -m 6G -display none -monitor none -serial file:/vm/console$which.log \
			-drive file=/vm/disk$which.qcow2,if=virtio,cache=unsafe -drive file=/vm/seed$which.img,if=virtio,format=raw \
			-nic user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:2222-:22,hostfwd=tcp::9443-:9443,hostfwd=tcp::7443-:7443" >/dev/null
	;;
down) docker rm -f "$name" ;;
on) docker start "$name" >/dev/null ;; # again, with the disk as it was. The guest turns itself off with `poweroff`
open) exec socat "TCP-LISTEN:$2,bind=127.0.0.1,fork,reuseaddr" EXEC:'./vm.sh pipe' ;;
pipe)
	# From inside the guest: through its own port, the answers to this machine's address would go to the guest's docker0.
	# shellcheck disable=SC2086 # a list of options
	exec docker exec -i "$name" ssh $opts -W 10.0.2.15:9443 root@127.0.0.1
	;;
ssh)
	shift
	# shellcheck disable=SC2086 # a list of options
	docker exec -i "$name" ssh $opts root@127.0.0.1 "$@"
	;;
put)
	# shellcheck disable=SC2086 # a list of options
	docker exec -i "$name" ssh $opts root@127.0.0.1 "cat > '$3.new' && chmod 755 '$3.new' && mv '$3.new' '$3'" <"$file"
	;;
*) exit 2 ;;
esac
