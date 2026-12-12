# The network

The guest has no network stack: an internet socket's connection is a
byte channel the VMM dials on a host socket, so the host's TCP/IP does
the protocol.
Loopback stays inside the guest. The guest reaches wherever the host
does, as a container does.

## How it works (`net.rs`, `net/local.rs`, `net/host.rs`; the VMM's `crates/vmm/src/net.rs`)

A socket is in one of four states (`net.rs`'s `State`), and each socket
call matches on it:

- `Unconnected`: inside the guest, neither listening nor connected,
  where a Unix socket starts.
- `Listening`: its queue of connections for `accept`.
- `Connected`: connected inside the guest (`net/local.rs`: loopback,
  Unix, a socketpair), a `Stream` and the peer's address.
- `Host`: the VMM's (`net/host.rs`), where an internet socket starts:
  a channel once it connects (a datagram socket's, once it sends or
  connects), or none yet.

Listening, or connecting to a listener in the guest, replaces a host
socket, hanging up its channel. A connected socket's connect is `EISCONN` (a
datagram socket may connect again), a listening one's `EINVAL`, and so is
listening once connected inside the guest. The type, family, own address
once bound, and options are the socket's in every state; `net.rs`'s `addr`
reads and writes the addresses.

Internet sockets go to the VMM at the socket level, as gVisor's host
network and libkrun's TSI do: the VMM holds a host socket for each
connection, so the host's TCP/IP does the protocol, and there is no
network stack in the guest and no network card. `nook` gives every run
the network, as Docker gives a container by default, and no option takes
it away (an RL episode that must repeat exactly replays its journal, or
uses no network). The calls are `vmm.md`'s: a connection is a channel
the kernel numbers and DIALs, its bytes go out by SEND and come in by
RECV, and HANGUP ends it. A stream's connect goes on in the background:
a non-blocking one is `EINPROGRESS` (`EALREADY` again), its poll says
when it is done (`CONNECTED` or `REFUSED` came), and `SO_ERROR` how;
a blocking one blocks until then. Requests' connect timeouts wait so,
where a connect that waited on the host's two minutes of retries failed
instead. A datagram socket's channel is dialed at its first send or
connect, only for its family; a datagram the host's socket can't send at
once is lost, as on a network.

The kernel keeps each channel's state as RECV's messages left it
(`net/host.rs`'s `Channel`): the bytes that came and aren't read yet
(at most 256 KiB, or 64 datagrams: a RECV gives a channel no more credit
than its room), whether it is connected or refused, its end (`CLOSED`)
or how it broke (`RESET`), and how much of the send window is used. A
receive or poll that finds nothing there looks first (a RECV with no
wait, listing every channel that may bring something), so most reads of
a busy connection, and polls of a ready one, cost no VM exit. A stream's
receive takes all there is up to its buffer, looking again while a RECV
filled a channel's credit, as Linux's does (tokio takes a short read as
the socket drained and waits for an edge; uv's downloads timed out so).
Each message that comes is an event (`proc::notify`), so EPOLLET
reports bytes as a new edge. A connection's error comes after the bytes
before it, once, as Linux gives it: the next receive or send finds it,
then reads find the end and sends `EPIPE`. A send takes what fits in
the window (`SEND_WINDOW`, 1 MiB, less what the host hasn't sent on)
and one SEND (64 KiB), and with none left, would block until `SENT`
gives room back. A peek (`MSG_PEEK`, how wget reads a response's head)
copies what is in the channel and leaves it; on loopback or a Unix
socket or a socketpair it copies what waits in the stream and leaves it
(`pipe::Stream::recv`; Chromium and chromedriver peek so).

A send can name an address and a receive reports the sender, so UDP
works connected or not; `sendmmsg` and `recvmsg` (the resolvers' calls)
are `sendto` and `recvfrom` over iovecs (`net.rs`'s `sendmsg` and `recvmsg`,
which also read
and writes the control messages a Unix socket passes).

The kernel keeps what programs see: the fd, the addresses, and
readiness, from the channel's state; what a program found not ready (a
poll, or a receive, send, or connect that would block) is what the VMM
waits for when no thread can run (`wait`: a RECV with the earliest
timeout, so time passes for real only while a program waits on a
channel); a channel's
error makes it readable and writable, and its end readable, for the next
call to find.
Options are accepted, changing nothing, but kept: `getsockopt`
reads one back as set (gRPC checks `TCP_NODELAY` so), `SO_TYPE` as the
type, `SO_ERROR` how a non-blocking connect went, and 0 for anything
else;
`SO_PASSCRED` on a connected Unix socket also gives its reads the
sender's credentials (set before connecting, it does nothing, logged as
missing).
A connect to `AF_UNSPEC` dissolves the association (getaddrinfo reuses
its socket so); a connected stream socket is `EISCONN`.

Loopback stays in the guest, as a container's own localhost does:
binding is to a loopback address or any address (others
`EADDRNOTAVAIL`), ports kept per family (port 0 picks the next free one
in 32768-60999 after the last it picked, so a port bound and closed isn't
picked again at once: Jupyter finds free ports so), `listen` makes a queue, and a stream's connect to that port at
127.0.0.1, ::1, or any address puts a connection in it (an IPv4 connect
reaches an IPv6 listener when no IPv4 one listens there): two pipes, one each
way (`Stream`), the same as a socketpair. A client bound to any address
is then from the address it reached, as Linux picks it (Redis lets only
loopback peers in). With nothing listening there, a stream's connect goes to
the host's same port (`ECONNREFUSED` if nothing listens there either). A datagram socket's connect
goes to the VMM always, having no listener to reach. Our layer on top
of every image (`import::etc`) puts an `/etc/hosts` naming localhost in
place of the image's, as Docker does in every container, so `localhost` resolves.

Unix stream sockets work the same way, by path: `bind` makes a socket
file, `connect` finds its listener by the file's inode (`ENOENT` with no
file, `ECONNREFUSED` with no listener), and once connected they pass
files as a socketpair does (Python's multiprocessing forkserver passes
fds so). A
`socketpair` is two Unix sockets, stream or seqpacket, connected at
once (`files.md` has the rest). An unnamed sender (a socketpair's end,
an unbound client) has an empty address in a receive. Abstract names (a
leading NUL) aren't there: binding one is `EINVAL`, and connecting to one
is refused, as Linux answers for a name no one bound, so libxcb goes on
to the X server's path (Xvfb binds both); both are logged as missing.
Datagrams, and the abstract name Linux binds an unbound socket to at
`listen`, aren't there either.

The VMM's sockets are the host's, and nothing limits where they go: the
host's own addresses (a loopback port no listener in the guest takes is
the host's), private and link-local networks, and cloud metadata at
169.254.169.254. A host running untrusted code firewalls what it must,
as for containers. It used to refuse those, which failed requests'
timeout tests (they connect to 10.255.255.1, which drops it, and expect
the timeout).

There is no netlink: an `AF_NETLINK` socket is `EINVAL`, logged as
missing (not Linux's `EAFNOSUPPORT` for a family it lacks: ZeroMQ, a
Jupyter kernel's, takes `EINVAL` from `getifaddrs` for no interfaces, as
on WSL 1, and aborts on any other error), so `getifaddrs` and `if_nameindex` fail, and glibc's
`AI_ADDRCONFIG`, unable to look, assumes both IPv4 and IPv6 (a name
resolves to its IPv6 addresses too, where a Docker container with no IPv6
address gets IPv4 only). The programs that listed the interfaces, Postfix
(mailman) and gloo (the torch parallelism tasks), are left out
(the measurements).

DNS is the program's own (libc reads `/etc/resolv.conf` and asks over
UDP), so it needs only that file: our layer on top puts one in place of
the image's, naming Docker's fallback resolvers, Google's 8.8.8.8 and
8.8.4.4. Docker copies the host's instead, but those are often private
addresses (a cloud network's resolver), which a replay's or another
host's network may not reach; public ones work from anywhere, and every
run, wherever recorded, has the same file.

Open connections are host state, outside the VM: they won't survive a
branch of the VM (in the copy, RECV says each channel is `RESET`,
`ECONNRESET`, at once, so the program finds out: a connect still going
on fails with it; a datagram socket's channel is dialed again at its
next send, so a resolver's retry gets through), and a replay never
opens them (the journal has what RECV brought).
