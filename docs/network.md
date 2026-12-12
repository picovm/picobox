# The network

The guest has no network stack: an internet socket's connection is a
byte channel the VMM dials on a host socket, so the host's TCP/IP does
the protocol.
Loopback stays inside the guest, so the host's 127.0.0.1 is out of its
reach. The guest reaches wherever the host's sockets do, unfiltered
(below), the host itself at its other addresses (Docker's bridge,
172.17.0.1, as a container reaches it), and a guest's TCP listener is
one on the host too, at its environment's own loopback address,
as `docker run -p 127.x.y.z:P:P` would make it for each port; with
`--no-publish`, none.

## How it works (`socket.rs`, `net.rs`; the VMM's `picobox-vmm/src/live.rs`)

A socket is in one of six states (`socket.rs`'s `State`), and each socket
call matches on it:

- `Unconnected`: inside the guest, neither listening nor connected,
  where a Unix socket starts.
- `Listening`: its queue of connections from inside the guest for
  `accept` (`accept4`'s flags but SOCK_NONBLOCK and SOCK_CLOEXEC are
  EINVAL first, as Linux's), and an internet socket's listening channel
  on the host (below), if the host could listen.
- `Connected`: a stream connected inside the guest (loopback,
  Unix, a socketpair), its `PipeEnds` and the peer's address; or a route
  netlink socket (its peer `Addr::Netlink`), its `PipeEnds` holding the
  answers.
- `Datagram`: a Unix datagram socket, its `PipeEnds` (below) and the peer it
  connected to, if any (none: its getpeername is `ENOTCONN`).
- `Fixed`: one of the VMM's fixed channels (`boot_channel`): `CONTROL`,
  our init's fd 0, or `STDOUT` or `STDERR`.
- `Host`: the VMM's (`net.rs`'s `Dialed`), where an internet socket
  starts, in a phase of its own, each holding only what it has: a stream
  `Unconnected`, then `Connecting` (a channel and the peer, the outcome
  not yet told to the program: by a poll finding it done, `SO_ERROR`, or
  a connect again), then `Connected`, or `Failed` (the
  channel kept, the host's socket responding to the reads, writes, and polls,
  no peer, until a connect again dials anew); a datagram socket one
  `Datagram` phase, a channel once it sends (let go when a
  branch's copy loses it) and a peer once connected, each without the
  other. A channel is hung up as the phase holding it goes.

Listening, or connecting to a listener in the guest, replaces a host
socket, hanging up its channel. A connected socket's connect is `EISCONN` (a
datagram socket may connect again), a listening one's `EINVAL`, and so is
listening once connected inside the guest. The type, family, own address
once bound, and options are the socket's in every state. The end of
`socket.rs` reads and writes addresses: a program's sockaddr is read
once, at bind and connect, into an `Addr` (a Unix socket's path, `Unnamed` for an unnamed
one, or an internet `SocketAddr`, its flow and scope 0),
which the socket keeps as its own address and its peer's, and written
as a sockaddr wherever one goes out (to the program, a sockaddr_in's or
sockaddr_in6's length, or a Unix one's family, path, and NUL, whatever
bind or connect was given, as Linux's); to the VMM it goes as the
`SocketAddr` itself (a DIAL's peer, a SEND's, a connected datagram
socket's for its sends without an address), which abi's `encode` writes
as a sockaddr and `decode` reads back; a
datagram's sender from the host is
read and written the same way. A program's address is at most a struct
sockaddr_storage's 128 bytes (a longer one is `EINVAL` at bind, connect,
and sendto, and cut at sendmsg, as Linux's), so none past it is copied;
a sendto's that isn't an internet address fails in the kernel, as the
host's Linux answers it (`EAFNOSUPPORT` on an IPv4 socket, `EINVAL` on an
IPv6 one), as no request can carry one.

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
on the host (`setup.sh` widens it to every group until the next reboot
where it doesn't: some hosts come with "1 0", no group); where it
doesn't, that first send is `EACCES`, where Linux's `socket` would be. Another protocol is
`EPROTONOSUPPORT`, logged as missing, and a raw socket `EINVAL` (so
busybox's `ping`, which asks only for a raw one, fails).
A reply's TTL, a control message (`IP_RECVTTL`) on the host, is not
passed on: Wine and iputils print TTL 0. Every address a request names
is an internet one (`decode` refuses another), which the host passes to
its calls as a sockaddr again, and a datagram's sender comes back as the
host's recvfrom wrote it. `pbox` gives every run
the network, as Docker gives a container by default, and no option takes
it away (an RL episode that must repeat exactly replays its journal, or
uses no network). The calls are `vmm.md`'s: a connection is a channel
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
edges in one count (`net::EDGES`), keeping each channel's last, and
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
asks once its walk of its sets meets a host socket, `files.md`), each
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
threads wait on when no thread can run (`net::poll_host`: a POLL with the earliest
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
the second of a request's two writes waited 40 ms for the first's
delayed ACK, and a program's own options never reach
the host's socket.
Options are accepted, changing nothing, but kept, each logged as
missing once (`setsockopt(level, name)`, `SO_RCVTIMEO` and `SO_SNDTIMEO`
among them: a wait has no timeout) but those harmless to
leave (`TCP_NODELAY`, on always; `SO_REUSEADDR` and `IPV6_V6ONLY`, a
binding being the guest's own, where `SO_REUSEPORT`'s shared port isn't
there: logged; `SO_RCVBUF` and `SO_SNDBUF`, the host's buffers sizing
themselves; `IP_TOS`; and `SO_PASSCRED`, taken on a Unix socket):
`getsockopt`
reads one back as set (gRPC checks `TCP_NODELAY` so), `SO_TYPE` as the
type, `SO_ERROR` how a non-blocking connect went, `SO_SNDBUF` never set
as a connection's room (64 KiB, a pipe's: Thunderbird's IPC aborts on 0),
`IP_OPTIONS` as none (no bytes: sshd refuses a connection whose options
it reads, zeros too),
`SO_PEERCRED` as the peer's pid, uid, and gid as it connected (or, a
client's, as its server listened; a socketpair's, its maker's; a socket
not connected inside the guest, the caller's own),
and 0 for anything else, logged as missing (even where Linux's is 0
too, as `SO_KEEPALIVE`'s);
`SO_PASSCRED` on a Unix socket also gives its reads the sender's
credentials, set before connecting or after (a receive reads it from the
socket's options).
A connect to `AF_UNSPEC` dissolves a host socket's association and
hangs up its channel (getaddrinfo reuses its socket so), the next
connect (a datagram socket's send too) dialing a new one, as Linux's
disconnect resets a stream and drops a datagram socket's port; a Unix
socket's is `EINVAL`, a stream connected inside the guest `EISCONN`,
where Linux's disconnect succeeds (no program has needed it).

Loopback stays in the guest, as a container's own localhost does:
binding is to a loopback address, eth0's (below), or any address (others
`EADDRNOTAVAIL`), ports kept per family and type (a UDP socket's port
is free for TCP, as on Linux; port 0 picks the next free one in
32768-60999 after the last it picked, so a port bound and closed isn't
picked again at once: Jupyter finds free ports so) in the bound
sockets' table (`BOUND`: each socket held weakly, by family, type, and
port, until its
`Drop`, so one bound and closed leaves nothing; a Unix socket bound to a
path is held by its name there, `fs::Body::Socket`), `listen` makes a queue, and a stream's connect to that port at
127.0.0.1, ::1, or any address (reaching loopback, as Linux's: the
peer and the source accept sees are 127.0.0.1 or ::1) puts a connection in it (an IPv4 connect
reaches an IPv6 listener when no IPv4 one listens there): two pipes, one each
way (`PipeEnds`), the same as a socketpair. A client bound to any address
is then from the address it reached, as Linux picks it (Redis lets only
loopback peers in). A socket's own address (`Socket::local`) is none
until bound or accepted: a port, a Unix socket's path, or an accepted
one's listener's. Only a port is in the table, and a socket's `Drop`
takes its port out only if the entry there is its own, now dead: an
accepted one's names a port its listener holds. With nothing listening there, a stream's connect is
`ECONNREFUSED` at once, as in a container: the guest's loopback is its
own, so one trial's `curl localhost:8000` reaches neither the host's
services nor another environment's server. The host is reached at its
other addresses (below).

A listener's queue holds listen's backlog and one more, as Linux's (the
backlog at most somaxconn's 4096; listening again sets a new one, waking no
connect that waits), so a
server that never accepts doesn't keep every connection, two pipes each.
Past it, a blocking connect waits for an accept to make room, or for the
listener's close (then `ECONNREFUSED`), as a Unix stream's does on
Linux, and a loopback TCP one whose SYN is dropped. A non-blocking Unix
connect is `EAGAIN` then; a non-blocking TCP one joins the queue anyway,
where Linux's stays `EINPROGRESS` until an accept makes room.

Each environment has a loopback address of its own on the host
(`running.md`: 127.0.81.1 and up, free ones, or `pbox run -d --publish
127.x.y.z`'s), and a listen of an internet stream is also the host's
there, so a server in the guest is reached from the host (a GUI through
noVNC, a dev server, Jupyter):
`listen` LISTENs on a channel at the guest's port (the port alone
crosses, whatever address the guest bound), and the host binds that
port at the environment's address (`Net`'s `listen_at`, held for it
alone by the env server's `Held::Address`; loopback
only: nothing beyond the host reaches in), with SO_REUSEADDR, and
listens, non-blocking. With `--no-publish` (`listen_at` none) the host
answers `EACCES` and the listener is the guest's alone, unlogged:
benchmark runs on a shared host stay apart. Otherwise an environment's
servers are on the host's loopback, where any local user reaches them: a server
in the guest without authentication of its own is open to all of them,
so on a shared machine an environment is started with `--no-publish`; a harness reaching its guest
through exec needs no listener published. A branch's copy has an address of its own: the original's
listeners (`Net::listeners`, a channel and port each) are kept
(`Held::Pending`, a snapshot's too), and the copy, before its VM
resumes, takes a free address and listens on each again, on its
channel at its port (`env/server.rs`'s `listen_again`), so the guest
sees no change and no POLLNVAL, and its server answers there as the
original's answers at its own. A port it can't take there (a host
server on 0.0.0.0 at that port, started since), or each with no address
free, is the copy's alone, as a lost listener's (below): the branch goes
on (a tree search's hundreds of branches don't die over one port), and
says so, "port P isn't reachable in the copy: <error>", in the copy's
record (`unreachable`) and on `pbox branch`'s stderr. The tests' VMs listen at
`LISTEN_AT`, 127.0.9.9. A port the host can't take there
(`EADDRINUSE`) leaves the listener the guest's alone, logged as
missing. A VM holds at most 64 host listeners
(`MAX_LISTENERS`): a listen past them is `EMFILE`, as when out of fds,
so a guest can't take the host's ports without end. `accept` takes the
in-guest queue
first, then ACCEPTs on the listening channel, naming the channel the
kernel picked for the connection (`into`): the host `accept4`s onto that
channel and responds with it and the peer's sockaddr (`-EAGAIN`: none
yet, and the listener awaits POLLIN). The accepted socket is a host
stream connected (`Dialed::Connected`), so it reads, writes, and polls
as a dialed one; an IPv6 listener's IPv4 peer is IPv4-mapped, as
Linux gives it. An accept with no fd left (`EMFILE`, which it returns)
drops the connection it took from the host (its peer reads the end),
logged as missing, where Linux's stays queued: the listener isn't
readable again at once, so a server's poll loop doesn't spin
(a known difference from Linux). Out of host channels, it is dropped the same way,
`ENFILE` (Linux's for a system out of files), logged as missing: taken
onto the channel past those dialed (`net::PAST_DIALED`, never waited
on) and hung up at once. Out of the host's own fds, the accept fails
(`EMFILE`): with no fd for the connection, before taking it, which stays
queued on the host, the listener readable, as Linux's at ENFILE; with
one for it but none for its edges' epoll (live.rs's `watch`), after,
the connection dropped (its peer reads the end). The listener's readiness is its queue's or its
channel's POLLIN (the host's poll of a listening socket), its EPOLLET
events the queue's count and the channel's edges, and its close the
channel's HANGUP (all), which closes the host's socket. An accept's
response is an input as a RECV's, recorded in the journal (the VMM checks it names the channel asked for: `check_response`), so a session with
incoming connections replays. A branch of a restored or replayed
snapshot (`pbox restore`, `pbox replay --at`) has lost the host's
listeners the checkpoint's or journal's VM had, and each goes on in the
guest alone, as it would with `--no-publish` (its new listens are the host's,
at its own address): once a POLL finds the channel gone (POLLNVAL), the
listener's readiness lets the channel go (HANGUP, which the copy's host,
not knowing it, answers 0) and is its queue's alone, not readable for
the POLLNVAL; an accept that comes first, blocked in it at the checkpoint,
gets the host's `ECONNRESET`, lets it go the same way, and waits on the
queue or is `EAGAIN`. Else a poll would find it readable, and a
blocking accept on it wait for ever (Xvfb's `-listen tcp` one, under
Selenium's image, while its clients waited on its Unix socket). An EPOLLET entry on it may see
one edge more as the channel's edges leave its count (an accept's
`EAGAIN`). A
client in the guest connecting to its own listener stays inside. A datagram socket's connect
goes to the VMM, at its first send, having no listener to reach. Its bind stays in
the guest (`getsockname` reads it back), but its sends and receives go
through its host socket, on a port the host picks: nothing sent to the
bound address arrives, so UDP between the guest's processes doesn't work
(LMbench's lat_udp; logged as missing), and a datagram to the guest's
own address (loopback, any address, eth0's) is `EPERM` in the guest
(`Dialed::send`), never sent: the host's sockets would take it to the
host's loopback. Our layer on top
of every image (`import::ours`) puts an `/etc/hosts` naming localhost,
and the hostname (`picobox`) at the guest's address, in place of the
image's, as Docker does in every container, so both resolve (sudo warns
"unable to resolve host" when its own name doesn't).

Unix stream sockets work the same way, by path: `bind` makes a socket
file, `connect` finds its listener by the file's vnode (`ENOENT` with no
file, `ECONNREFUSED` with no listener), an open of the file is `ENXIO`,
as Linux's, and once connected they pass
files as a socketpair does (Python's multiprocessing forkserver passes
fds so). A
`socketpair` is two Unix sockets, stream or seqpacket, connected at
once (`files.md` has the rest); any other family or type is `EOPNOTSUPP`,
logged as missing. An unnamed sender (a socketpair's end,
an unbound client) has an empty address in a receive. An abstract name
(a leading NUL, as long as the address says) is bound in a namespace of
its own, `ABSTRACT`, beside the files' paths, of all types: a second bind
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
asks the connected peer's queue: a known difference from Linux). A datagram's sender is
not kept: a receive reports it unnamed, logged as missing when the
sender was bound.

The VMM's sockets are the host's, and a guest's address goes to them as
it is, unfiltered, as a container's (`design.md`, Limits): every way out,
a DIAL (again too) and a datagram's SEND with an address, names a decoded
`SocketAddr` (an IPv4 UDP socket's sendto to AF_UNSPEC is read as
AF_INET's by the kernel first, as Linux's), which the host's sockets
route. What a guest reaches is then what a container on Docker's
network reaches: the internet, private networks (requests' timeout
tests connect to 10.255.255.1, which drops it, and expect the timeout),
the host's services on its addresses other than loopback (the bridge,
172.17.0.1, the LAN), cloud metadata (169.254.169.254), and other
containers on 172.17/16; `design.md`'s Limits says why. Not the host's
loopback: the guest's own addresses are answered inside (above), so a
program's connect or datagram there never crosses; only a kernel taken
over could ask for one, which the VMM would dial (another environment's
listener at its address too). A host that must hide more firewalls it, as for
containers.

Netlink is route sockets alone (`socket.rs`'s socket and its answers, `route`), enough for
`getifaddrs`, `if_nameindex`, and iproute2's and busybox's `ip`: an `AF_NETLINK` socket of
`NETLINK_ROUTE`, raw or datagram, answers each request sent in a packet
pipe of its own, a message per send. The answers are canned: an
RTM_GETLINK dump, and an RTM_GETADDR and an RTM_GETROUTE dump of IPv4,
each ended by NLMSG_DONE, are bytes captured once from a container on
Docker's network (picobox-kernel/data's `rtm_getlink.bin`,
`rtm_getaddr.bin`, and `rtm_getroute.bin`; `data/make.sh` captures them
again); only each message's sequence number
is set, the request's, and its port id, the socket's own, 0 (as `bind`
and `getsockname` name it, whatever port id the request put). So the interfaces are lo (127.0.0.1/8) and eth0
(172.17.0.2/16), indexes 1 and 2, with all Docker's attributes (its
counters too, as they were); eth0's address is the guest's own, as
loopback's (a bind to it stays in the guest, a connect to it reaches a
listener there: gloo listens on the address it finds). An IPv6 dump of addresses or routes is
NLMSG_DONE alone and an address dump of all families IPv4's: Docker's lo
has ::1 as well, left out so glibc's `AI_ADDRCONFIG` finds IPv4 and no
IPv6, as in a Docker container. As Linux's,
a message whose length is wrong or without NLM_F_REQUEST gets no
answer (only a send's first message is read, glibc sending one; more
are logged as missing), an RTM_GETLINK of one interface by its index
(iproute2's `ip route` names a route's device so) is that interface's
message of the dump, flags 0 (`rtm_getlink_1.bin` and `_2.bin`, cut from
the dump by `data/make.sh`), and any other request (not a dump, or
another type) is an NLMSG_ERROR of `EOPNOTSUPP` echoing it, logged as
missing; a request of 256 KiB or more is `EMSGSIZE` (Linux's limit is its send
buffer's, 208 KiB; a bound too, as an error's answer echoes the request), an answer
that doesn't fit beside what is unread the pipe's `EAGAIN` (Linux's `ENOBUFS`: a known difference from Linux),
and files passed with a request go nowhere. Its shutdown drops a half,
as a Unix socket's (Linux's is `EOPNOTSUPP`): shut for writing, a
request is `EPIPE` (SIGPIPE without `MSG_NOSIGNAL`). Another netlink protocol (audit,
sock_diag) is `EPROTONOSUPPORT`, as a kernel without it (libaudit takes
it for no audit), a netlink stream `ESOCKTNOSUPPORT`, both logged as
missing.

Our layer on top also puts fixed text in /proc/net, as Linux writes
it: `dev`, the two devices with netlink's counters, and `route`,
Docker's routes (its gateway 172.17.0.1; each line's padding to 127
characters left out), which `route -n` and `netstat` read.

A socket's ioctls of devices (`socket.rs`'s `device_ioctl`) answer for
the same two, those the JDK's `NetworkInterface` asks (Gradle's, in
`programs.md`): `SIOCGIFCONF` lists lo's and eth0's names and IPv4
addresses, a struct ifreq each, as many as fit whole in the buffer
(with none, NULL, the length all take); and of the interface an ifreq
names (`ENODEV` for another), `SIOCGIFFLAGS` (lo up, loopback, running;
eth0 up, broadcast, running, multicast: netlink's flags, but
`IFF_LOWER_UP`, past the short), `SIOCGIFINDEX` (1 and 2),
`SIOCGIFNETMASK` (/8 and /16), and `SIOCGIFBRDADDR` (eth0's
172.17.255.255, lo's 0.0.0.0, as Linux's); eth0's two follow from
abi's `GUEST_IP` and `GUEST_PREFIX` (netlink's captured answers hold
the /16 too, apart). They are answered on a socket of any family,
where Linux answers an IPv6 or Unix socket's netmask or broadcast
address with `ENOTTY`; the rest (a MAC, an MTU: Wine's `ipconfig`) are
`ENOTTY`, logged.

DNS is the program's own (libc reads `/etc/resolv.conf` and asks over
UDP), so it needs only that file: our layer on top puts one in place of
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

## Design notes (decided, not built)

**Rejected: a host socket's readiness as a count**: POLLs and
host syscalls fell, wall time didn't.

**Considered, waiting on a measurement:** a ring pair between guest and
VMM, as io_uring's. A ring written
while the guest runs is an input replay can't place, so completions
would be read only at a synchronous call, and it reopens design.md's one
port and synchronous calls. Its trigger: the profiler's time mode on
real network tasks showing VM exits a large share of wall time; then
first a batched call, and rings only if that isn't enough. Before both,
the program's buffer written directly by the VMM (saving the copy from
the call buffer, about 20 to 30 kernel lines), taken if the same profile
shows that copy a real share of a real download.
