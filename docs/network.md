# The network

The guest has no network stack. Each connection of an internet socket
is a byte channel that the VMM opens as a host socket, so the host's
TCP/IP does the protocol work. Loopback stays inside the guest, so the
host's 127.0.0.1 is out of the guest's reach. Any other address is
reached as the host's sockets reach it, unfiltered, including the
host's own other addresses, as a container reaches its host's bridge
([design.md](design.md)'s Limits says what that reaches). A guest's TCP listener is one on
the host too, at its environment's own loopback address, as `docker run
-p 127.x.y.z:P:P` would make it for each port. With `--no-publish`
there is none.

## How it works (`socket.rs`, `inet.rs`, `netdev.rs`; the VMM's `picobox-vmm/src/live.rs`)

A socket's state is `socket.rs`'s `State`: inside the guest (not yet
connected, listening, connected over loopback, a Unix socket or a
socketpair, a Unix datagram socket, or a route netlink socket), one of
the VMM's fixed channels (`CONTROL`, `STDOUT`, `STDERR`), or `Host`, an
internet socket the VMM holds (`inet.rs`'s `Inet`). A program's address
is read once, at bind and connect, and written back as it was given
wherever one goes out. One longer than a sockaddr_storage's 128 bytes
is `EINVAL` at bind, connect, and sendto (cut at sendmsg), as Linux's;
a sendto's that isn't an internet address fails in the kernel
(`EAFNOSUPPORT` on an IPv4 socket, `EINVAL` on an IPv6 one), as no
request can carry one.

Internet sockets go to the VMM at the socket level, as gVisor's host
network and libkrun's TSI do: the VMM holds a host socket for each
connection, so the host's TCP/IP does the protocol, and there is no
network stack in the guest and no network card. So an internet socket
is TCP, UDP, or an ICMP datagram socket (Linux's ping socket, of
ICMPv6 for IPv6: Wine's and iputils' `ping`), which is a UDP socket's
twin: dialed (a DIAL of the ICMP `DialKind`) at its first send, the host's own
ping socket, its echoes and replies its datagrams, the host's kernel
setting each echo's identifier and checksum. The host's
`net.ipv4.ping_group_range` must take pbox's user, as for a `ping` run
on the host: `setup.sh` admits the group of the user who runs it;
on a host whose range leaves pbox's user out, the first send is `EACCES`,
where Linux's `socket` would be. Another protocol,
and a raw socket, is `EAFNOSUPPORT`, logged as missing (so busybox's
`ping`, which asks only for a raw one, fails).
A reply's TTL, a control message (`IP_RECVTTL`) on the host, is not
passed on: Wine and iputils print TTL 0. Every address a request names
is an internet one (`decode` refuses another), which the host passes to
its calls as a sockaddr again, and a datagram's sender comes back as the
host's recvfrom wrote it. `pbox` gives every run
the network, as Docker gives a container by default, and no option takes
it away (an RL episode that must repeat exactly replays its journal, or
uses no network). The calls are [vmm.md](vmm.md)'s: a connection is a channel
the kernel numbers and DIALs, its bytes go out by SEND (with an address, a
datagram's) and come in by RECV, a POLL says which are ready, and
HANGUP ends it (a direction, or all of it). Each socket call
is a call on its channel, responded to at once from the host's socket (only
a POLL waits), whose
buffers hold the bytes both ways and do the flow control: the kernel
keeps no bytes, and a send takes what the host's socket takes now, at
most one SEND (256 KiB, `MAX_SEND`), and would block if none (a peer that doesn't
read stops it, as on Linux; a close returns at once, the host's socket
sending what it holds as Linux's does). A stream's connect goes on in
the background: a non-blocking one is `EINPROGRESS` (`EALREADY`
again), its poll says when it is done (writable, or an error), and
`SO_ERROR` how; a blocking one blocks until then. Writable with no error
or hangup in a POLL's response, it is done, connected from then on (its
`getpeername` the peer: Rust's `connect_timeout`, then `peer_addr`, asks
no `SO_ERROR`), as a stream is writable only once established; else the
kernel asks by a DIAL on its channel again (as Linux's repeated connect answers it,
`EALREADY` still going on, done, or the error, the errno being the
host's to say). Done means the peer
acknowledged the SYN (`TCP_INFO`'s bytes acked, which the VMM reads
first), even if the connection was reset since: its bytes and the reset
are left for the reads, where a connect again disconnects a reset
socket, dropping what came (the guest asks later than a program on the
host would, and a peer that accepted, wrote, and reset in that time made
`create_connection` fail under load). Requests' connect timeouts wait so,
where a connect that waited on the host's two minutes of retries failed
instead. A datagram socket's channel is dialed at its first send, only
for its family: a UDP socket's connect only names its peer (so
getaddrinfo's sort, a connect a result on one socket that never sends,
makes no call), and its first send's DIAL connects the host's socket to
it, or a connect once it has its channel dials it again (the host's
connect again), so a connected socket takes only its peer's datagrams
and a port with nothing there is `ECONNREFUSED` at its next call, as on
Linux (glibc's resolver moves on to its next server at once); a ping
socket's host socket never connects, its sends naming the peer. A
datagram the host's socket can't send at once waits, as a stream's send does (`EAGAIN` if non-blocking).

A receive is a RECV (`MSG_PEEK` passed on: how wget reads a response's
head; `MSG_TRUNC` not, so a host datagram's receive says only what it
copied, and its `recvmsg` no `MSG_TRUNC` in `msg_flags`; `MSG_WAITALL`,
`MSG_OOB` and `MSG_ERRQUEUE` ignored, on any socket, logged as missing), so a read of a busy connection is a VM exit, as each read of a
host socket was before channels. A stream's receive
takes all there is up to its buffer, a RECV per `MAX_RECV` while each came
full, as Linux's does (tokio takes a short read as the socket drained
and waits for an edge; uv's downloads timed out so). A recvmsg
of a stream takes all there is too, through its bounce buffer of at
most `MAX_RECV` for the iovecs a part at a time while each part came
full (cut for one RECV, it left bytes an edge-triggered
reader never came back for: network.rs's
`an_edge_triggered_reader_drains_a_stream`); a datagram's is one RECV,
one datagram. Each arrival is
a new edge for EPOLLET, as on Linux, read dry or not (mio registers
every socket `EPOLLIN|EPOLLOUT|EPOLLET`): a poll can't see more bytes
come to a socket readable already, so the VMM watches each host socket
in an epoll of its own, edge-triggered, and a POLL responds with `EDGE` for a
channel that had one (bytes, a datagram, room to send, an error) since
a POLL last responded so for it. The kernel numbers every channel's
edges in one count (`inet::EDGES`), keeping each channel's last, and
wakes its waiters at each (a thread may wait for that edge); an EPOLLET
entry on a host socket reports it again once that number moved
(`poll.rs`; other files count their own events), so a socket's next
channel (a connect after a refusal) never repeats a number its entry
saw; an entry ready but
reported waits for the next `EDGE` alone, a hangup not ending its wait.
It is a response like any other, journaled, so a replay has the same
edges. A connection's error comes after the bytes before it, once, as
the host's socket gives it (one the stream's loop met after bytes is
kept for the next receive): then reads find the end and sends `EPIPE`.
A stream never connected (no channel) receives `ENOTCONN` and sends
`EPIPE`, as Linux's, and polls hung up and writable (`socket::ready`),
so a poller wakes to find it, not waits on nothing.
On loopback or a Unix socket or a socketpair a peek copies what a read
would take and leaves it (`pipe::PipeEnds::recv`; Chromium and
chromedriver peek so).

A send can name an address and a receive reports the sender, so UDP
works connected or not; `sendmmsg` (at most 1,024 messages a call, as
Linux's, its count an int) and `recvmsg` (the resolvers' calls)
are `sendto` and `recvfrom` over iovecs (`socket.rs`'s `sendmsg` and `recvmsg`,
which also read
and writes the control messages a Unix socket passes). A sendmsg gathers
its iovecs only up to what one send takes, a SEND's 256 KiB
(`MAX_SEND`; past a pipe's 64 KiB, so a seqpacket message too large
for one is still `EMSGSIZE`): gathered whole, a 64 MiB buffer was copied onto the
kernel heap at every call.

The kernel keeps what programs see: the fd, the addresses, and, for
readiness, a POLL that doesn't wait, one for all the host channels a
poll, select, or epoll_wait looks at (`poll_ready`; none, and no second walk
of its fds, when it looks at none, a poll of files alone; a select
asks once its walk of its sets meets a host socket, [files.md](files.md)), each
socket's `ready` taking its response: a POLL each was a VM exit per
socket per retried poll (an idle Chrome's). It asks each channel only what
its fds ask (POLLIN, POLLOUT, or both; both for one that asks neither,
which still hears of an error or hangup; an EPOLLET entry's edge too),
and a poller that blocks awaits only what its fd asked and the
channel isn't ready for (`poll_ready`, from each fd's own events): a select for reading a writable socket with nothing come is then the
POLL's own timeout, 8 bytes in a journal, where it was a response
saying writable (x11vnc's, most of a desktop's journal). One ready
for all that was asked of it, yet not what its fd asked (an error or
hangup alone, or POLLRDHUP, which a host socket never reports), awaits
its next edge: awaiting nothing, it left the idle wait nothing to wait
for, and the run ended as every thread blocked for good. What a
syscall found not ready (a poll, or a receive, send, or connect that
would block) is what its
thread waits on while it blocks, and the VMM waits for what the blocked
threads wait on when no thread can run (`inet::poll_host`: a POLL with the earliest
timeout, so time passes for real only while a program waits on a
channel; each channel once, for all its threads' events). There are
only as many channels as one POLL carries, 8,191, CONTROL among them (a
reader of stdin awaits it beside them), so 8,190 dialed: a dial past them is
`EADDRNOTAVAIL`, as a connect when local ports run out, logged as
missing (`manychannels.rs`), so a wait asks for
every channel awaited. A channel's
error or hangup makes it readable and writable, for the next call to
find, and its poll reports them as the host's socket does (`POLLERR`,
`POLLHUP`): a refused connect's is `POLLOUT|POLLERR|POLLHUP`, as Linux's,
which Rust's `connect_timeout` takes as the sign to ask `SO_ERROR`.
Every stream the host dials or accepts has Nagle off (`TCP_NODELAY`,
`live.rs`'s `NODELAY`), as nearly every client sets it: with it on,
the second of a request's two writes would wait 40 ms for the first's
delayed ACK, and a program's own options never reach
the host's socket.
Options are accepted and kept, changing nothing, each logged as missing
once (`SO_RCVTIMEO` and `SO_SNDTIMEO` among them: a wait has no timeout)
but those harmless to leave (`TCP_NODELAY`, on always; `SO_REUSEADDR`,
`IPV6_V6ONLY`, `SO_RCVBUF`, `SO_SNDBUF`, `IP_TOS`, and `SO_PASSCRED`).
`getsockopt` reads one back as set, `SO_TYPE` as the type, `SO_ERROR`
how a non-blocking connect went, `SO_SNDBUF` never set as 64 KiB,
`SO_PEERCRED` as the peer's pid, uid, and gid as it connected, and 0 for
anything else, logged as missing. A connect to `AF_UNSPEC` dissolves a
host socket's association (getaddrinfo reuses its socket so); a Unix
socket's is `EINVAL`, a stream connected inside the guest `EISCONN`.

Loopback stays in the guest, as a container's own localhost does:
binding is to a loopback address, eth0's (below), or any address (others
`EADDRNOTAVAIL`), ports kept per family and type (port 0 picks the next
free one in 32768-60999 after the last it picked, so a port bound and
closed isn't picked again at once: Jupyter finds free ports so).
`listen` makes a queue, and a stream's connect to that port at
127.0.0.1, ::1, or any address puts a connection in it (an IPv4 connect
reaches an IPv6 listener when no IPv4 one listens there): two pipes, one
each way, the same as a socketpair. With nothing listening there, it is
`ECONNREFUSED` at once: the guest's loopback is its own, so one trial's
`curl localhost:8000` reaches neither the host's services nor another
environment's server. A listener's queue holds listen's backlog and one
more, the backlog at most somaxconn's 4096; past it a blocking connect
waits for an accept to make room or the listener's close, a
non-blocking Unix one is `EAGAIN`, and a non-blocking TCP one joins the
queue anyway, where Linux's stays `EINPROGRESS`.

A listen of an internet stream is also the host's, at the environment's
own loopback address (below), so a server in the guest is
reached from the host: the port alone crosses, whatever address the
guest bound. With `--no-publish` the host answers `EACCES` and the
listener is the guest's alone, unlogged. A port the host can't take
there (`EADDRINUSE`) leaves the listener the guest's alone, logged as
missing, and past 64 host listeners a VM (`MAX_LISTENERS`) a listen is
`EMFILE`, so a guest can't take the host's ports without end. `accept`
takes the in-guest queue first, then the host's; its response is an
input, journaled, so a session with incoming connections replays. An
accept with no fd left (`EMFILE`) or no channel left (`ENFILE`) drops
the connection it took (its peer reads the end), logged as missing,
where Linux's stays queued, so a server's poll loop doesn't spin.

### Addresses on the host

Each `pbox run -d` and each branch takes the first address from
127.0.81.1 to 127.0.255.255 that no live environment holds
(`env/server.rs`'s `free_address`); `pbox run -d --publish 127.x.y.z`
names one, in 127/8 but not 127.0.0.0/24 (127.0.0.1 is where the
host's services are, out of a guest's reach), and no other live
environment's (`hold_address`). The environment's process holds its
address with a host UDP socket at port 65535, freed as the process ends, so a stopped
environment's is free again. With `--no-publish` an environment's
servers are its own: no host listeners, so benchmark runs on a shared
host stay apart (with `--publish` too, or either twice, `pbox run`
exits 2, as for an unknown option). Otherwise an environment's servers
are on the host's loopback, where every local user of the host reaches
them: on a shared machine, start environments with `--no-publish`, a
harness reaching its guest through exec.

A branch's copy takes an address of its own and, before its VM resumes,
listens again at each of the original's ports, so the guest sees no
change. A port it can't take there is the copy's alone: the branch goes
on and says so, "port P isn't reachable in the copy: <error>", in the
copy's record and on `pbox branch`'s stderr. A branch of a restored or
replayed snapshot (`pbox restore`, `pbox replay --at`) has lost the
host's listeners: each goes on in the guest alone, as with
`--no-publish`, once a POLL finds its channel gone (an accept blocked in
it at the checkpoint gets `ECONNRESET` first).

A UDP socket's bind stays in the guest (`getsockname` reads it back),
but it sends and receives through its host socket, on a port the host
picks: UDP between the guest's processes doesn't work (logged as
missing), and a datagram to the guest's own address (loopback, any
address, eth0's) is `EPERM`, never sent, as the host's sockets would
take it to the host's loopback. The init layer of every image
(`import::ours`) puts an `/etc/hosts` naming localhost, and the hostname
(`picobox`) at the guest's address, as Docker does, so both resolve.

Unix stream sockets work the same way, by path: `bind` makes a socket
file, `connect` finds its listener by the file's vnode (`ENOENT` with no
file, `ECONNREFUSED` with no listener), an open of the file is `ENXIO`,
as Linux's, and once connected they pass
files as a socketpair does (Python's multiprocessing forkserver passes
fds so). A
`socketpair` is two Unix sockets, stream or seqpacket, connected at
once ([files.md](files.md) has the rest); any other family or type is `EOPNOTSUPP`,
logged as missing. An unnamed sender (a socketpair's end,
an unbound client) has an empty address in a receive. An abstract name
(a leading NUL, as long as the address says) is bound in a namespace of
its own, `NAMES` (`Name::Abstract`, beside the ports), apart from the files' paths, of all types: a second bind
of it is `EADDRINUSE` while its socket lives, and connects and sends find
it there (systemd 245's NSS module binds one as a lock, and glibc aborts
useradd if that bind fails; Xvfb binds one beside its path, and libxcb
connects to it first). A name no one bound refuses, as Linux's.
One longer than a sockaddr_un is `EINVAL`, as any address that long.
The abstract name Linux binds an unbound socket to at `listen` isn't
there either.

A Unix datagram socket (Postfix's master and its postlogd, syslog's
`/dev/log`) is its own queue of datagrams, a packet pipe (`pipe::PipeEnds`
whose two ends are the same pipe, `Pipe::datagram`): a read takes one
datagram, dropping what doesn't fit (with `MSG_TRUNC` it says the
datagram's whole length, a peek too, as Linux's: so does a seqpacket
socket's and a netlink answer's, iproute2's `ip` sizing its buffer by a
peek of it into none; `recvmsg`'s `msg_flags` says `MSG_TRUNC` for
one cut short, with the flag or not), and waits on the pipe's read side
(a read of none waits however the socket shuts its write half); `bind`
names it by path as a stream's. A send goes into the queue of the
datagram socket bound at its address, or at the path it connected to
(connecting only names the path, found again at each send), its own
write half saying only whether it may send: `EPIPE` once shut for
writing, `ENOENT` with no file there, `ECONNREFUSED` with none bound
there or the one there shut for
reading (Linux's `EPIPE`), neither with SIGPIPE; `EPROTOTYPE` at a
stream's, `ENOTCONN` with neither address nor peer. A sender to a full
queue waits on that pipe's write side, which the receiver's read wakes
(a packet pipe's read always does). It polls writable always (Linux's
asks the connected peer's queue). A datagram's sender is
not kept: a receive reports it unnamed, logged as missing when the
sender was bound.

Netlink is route sockets alone (`netdev.rs`), enough for `getifaddrs`,
`if_nameindex`, and iproute2's and busybox's `ip`: an `AF_NETLINK`
socket of `NETLINK_ROUTE` answers each request with bytes captured once
from a container on Docker's network (picobox-kernel/data's
`rtm_getlink.bin`, `rtm_getaddr.bin`, and `rtm_getroute.bin`;
`data/make.sh` captures them again), only each message's sequence
number set. So the interfaces are lo (127.0.0.1/8) and eth0
(172.17.0.2/16), indexes 1 and 2; eth0's address is the guest's own, as
loopback's. An IPv6 dump is empty, so glibc's `AI_ADDRCONFIG` finds IPv4
and no IPv6, as in a Docker container. Any other request is an
NLMSG_ERROR of `EOPNOTSUPP`, logged as missing; another netlink protocol
(audit, sock_diag) is `EPROTONOSUPPORT`, as a kernel without it.

The init layer also puts fixed text in /proc/net, `dev` and `route`
(Docker's routes, its gateway 172.17.0.1), which `route -n` and
`netstat` read. A socket's ioctls of devices (`device_ioctl`) answer for
the same two interfaces, those the JDK's `NetworkInterface` asks:
`SIOCGIFCONF`, and of an interface by name (`ENODEV` for another)
`SIOCGIFFLAGS`, `SIOCGIFINDEX`, `SIOCGIFNETMASK`, and `SIOCGIFBRDADDR`;
the rest (a MAC, an MTU) are `ENOTTY`, logged.

DNS is the program's own (libc reads `/etc/resolv.conf` and asks over
UDP), so it needs only that file: the init layer on top puts one in place of
the image's, naming Docker's fallback resolvers, Google's 8.8.8.8 and
8.8.4.4. Docker copies the host's instead, but those are often private
addresses (a cloud network's resolver), which a replay's or another
host's network may not reach; public ones work from anywhere, and every
run, wherever recorded, has the same file.

Lookups, upstream with glibc and musl, and pip's from PyPI, are the
tests' ignored `the_internet` (network.rs; test.sh's header says when
to run it): the host's systemd-resolved stub, at 127.0.0.53, is the
host's loopback, out of the guest's reach, so the default tier makes
none.

Open connections are host state, outside the VM: they won't survive a
branch of the VM (in the copy, a call on each channel but a DIAL, which dials it anew, is `ECONNRESET`,
and POLL responds at once that it is ready for what it awaits (its
`EDGE` too, if awaited), and `POLLNVAL` (gone, for the kernel), so the program's next call
finds the error: a
connect still going on fails with it (the kernel, finding `POLLNVAL`, asks
no DIAL again, which on a channel the host doesn't know would dial anew), an EPOLLET reader that had left
bytes unread hears of it, once, as on Linux (the kernel marks the
channel `gone`, its last edge kept, and awaits no more of it); a datagram
socket's channel is dialed again at its next send, so a resolver's retry
gets through; a DIAL again before any POLL found the channel gone dials a
new connection, not fixed), and a replay never opens them (the journal has what their
calls brought).
