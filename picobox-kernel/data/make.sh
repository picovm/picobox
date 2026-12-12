#!/bin/sh
# Remakes every file here, into the directory given (this one by
# default): `picobox-kernel/data/make.sh [dir]`. The netlink dumps need
# docker and its python:3-slim image; the rest only perl.
set -e
cd "${1:-$(dirname "$0")}"

# Route netlink's dumps (netlink.rs's LINKS, ADDRS, ROUTES), as a container
# on Docker's network has them: lo (127.0.0.1/8, index 1) and eth0
# (172.17.0.2/16, index 2), each dump's messages then NLMSG_DONE. Run with
# no other container on docker0, so this one is given 172.17.0.2 (else add
# `--network container:<it>` to share that one's network). A dump's
# request is its type and family; 0x301 is NLM_F_REQUEST and NLM_F_DUMP,
# and the loop reads up to NLMSG_DONE.
dump() {
	docker run --rm python:3-slim python3 -c '
import socket, struct, sys
s = socket.socket(socket.AF_NETLINK, socket.SOCK_RAW)
s.send(struct.pack("=IHHIIB3x", 20, int(sys.argv[1]), 0x301, 0, 0, int(sys.argv[2])))
out = b""
while out[-20:-14] != b"\x14\0\0\0\3\0":
    out += s.recv(65536)
sys.stdout.buffer.write(out)' "$1" "$2"
}
# RTM_GETLINK of AF_PACKET, as glibc asks.
dump 18 17 > rtm_getlink.bin
# RTM_GETADDR and RTM_GETROUTE (`ip route`) of IPv4 alone: Docker's lo
# also has ::1, left out because the guest has no IPv6.
dump 22 2 > rtm_getaddr.bin
dump 26 2 > rtm_getroute.bin

# The link dump's two links, each alone (netlink.rs's LINK_1, LINK_2):
# lo's, the first message (its length its first 4 bytes), and eth0's, the
# rest but NLMSG_DONE (20 bytes), with NLM_F_MULTI cleared (the flags at
# byte 6), as an RTM_GETLINK of one interface answers.
lo=$(od -An -tu4 -N4 rtm_getlink.bin | tr -d ' ')
head -c "$lo" rtm_getlink.bin > rtm_getlink_1.bin
tail -c +$((lo + 1)) rtm_getlink.bin | head -c -20 > rtm_getlink_2.bin
for n in 1 2; do
	printf '\0\0' | dd of=rtm_getlink_$n.bin bs=1 seek=6 conv=notrunc status=none
done

# statfs's answer (file.rs's STATFS), x86-64's struct statfs: f_type
# (TMPFS_MAGIC), f_bsize, f_blocks, f_bfree, f_bavail, f_files, f_ffree,
# f_fsid, f_namelen, f_frsize, then f_flags and f_spare, 0: 4 GiB in 4 KiB
# blocks, half of them free.
perl -e 'print pack "q<10 x40", 0x01021994, 4096, 1 << 20, 1 << 19, 1 << 19,
	0, 0, 0, 255, 4096' > statfs.bin

# uname's answer (pseudo.rs's UNAME), x86-64's struct new_utsname: six
# fields of 65 bytes, each its text and NULs: sysname, nodename, release
# and version (a Linux new enough for what programs check, which
# /proc/version repeats: import.rs's test checks they agree), machine,
# domainname.
perl -e 'print pack "a65 a65 a65 a65 a65 a65",
	"Linux", "picobox", "6.8.0", "#1 SMP Picobox", "x86_64", "(none)"' > uname.bin
