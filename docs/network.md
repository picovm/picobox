# The network

The guest has no network stack: its socket calls go to the VMM, which
makes them on host sockets, so the host's TCP/IP does the protocol.
Loopback stays inside the guest. The VMM decides where the guest may go.

## How it works (`net.rs`, `net/msg.rs`, `net/route.rs`; the VMM's `crates/vmm/src/net.rs`)

Internet sockets go to the VMM at the socket level, as gVisor's host
network and libkrun's TSI do: the VMM makes the calls on host sockets,
so the host's TCP/IP does the protocol, and there is no network stack in
the guest and no network card. `wl` gives every run the network, as
Docker gives a container by default; with `--network none` it gets none
(the VMM opens no socket; loopback in the guest still works: an RL
episode that must repeat exactly runs this way). Each guest socket has a
host socket. The VMM's connect blocks (the whole VM waits), and its
sends and receives don't.

A stream's receive takes all there is up to its buffer, in as many VMM
calls as that takes, as Linux's does (tokio takes a short read as the
socket drained and waits for an edge; uv's downloads timed out so); one
that leaves the host socket empty (a short read, or none without
blocking) is an event (`proc::notify`), so EPOLLET reports bytes that
come before the next epoll_wait, as a new edge on Linux (a receive about
to block makes none: two would wake each other for good). An error the
host gives after data waits in the socket for the next receive.
A peek (`MSG_PEEK`, how wget reads a response's head) is one VMM call
that leaves the bytes in the host socket; on loopback or a Unix socket
or a socketpair it copies what waits in the stream and leaves it
(`pipe::Stream::peek`; Chromium and chromedriver peek so).

A send can name an address and a receive reports the sender, so UDP
works connected or not; `sendmmsg` and `recvmsg` (the resolvers' calls)
are `sendto` and `recvfrom` over iovecs (`net/msg.rs`, which also reads
and writes the control messages a Unix socket passes).

The kernel keeps what programs see: the fd, the addresses, and
readiness: poll and epoll ask the VMM (a wait with no time to wait), and
what a program found not ready (a poll, or a receive or send that would
block) is what the VMM waits for when no thread can run; a host socket's
error or hangup makes it readable and writable, for the next call to
find. Options are accepted, changing nothing, but kept: `getsockopt`
reads one back as set (gRPC checks `TCP_NODELAY` so), `SO_TYPE` as the
type, and 0 for anything else (`SO_ERROR`: connecting finishes at once);
`SO_PASSCRED` on a connected Unix socket also gives its reads the
sender's credentials (set before connecting, it does nothing, logged as
missing).
A connect to `AF_UNSPEC` dissolves the association (getaddrinfo reuses
its socket so); a connected stream socket is `EISCONN`.

A VMM without the network (`Net::default()`, in tests and replays) opens
no host socket, whatever the kernel asks (a program could take over the
kernel, so the kernel can't be what decides), and the kernel's socket
then reaches only the guest's own loopback.

Loopback stays in the guest, as a container's own localhost does:
binding is to a loopback address or any address (others
`EADDRNOTAVAIL`), ports kept per family (port 0 picks one in
32768-60999), `listen` makes a queue, and a connect to that port at
127.0.0.1, ::1, or any address puts a connection in it (an IPv4 connect
reaches an IPv6 listener when no IPv4 one is there): two pipes, one each
way (`Stream`), the same as a socketpair. A client bound to any address
is then from the address it reached, as Linux picks it (Redis lets only
loopback peers in). With nothing listening there, the connect goes to
the VMM, which refuses it (`ECONNREFUSED`); a VMM without the network
refuses it too, and other addresses are `ENETUNREACH`. Flattening
(`import.rs`) puts an `/etc/hosts` naming localhost in place of the
image's, as Docker does in every container, so `localhost` resolves.

Unix stream sockets work the same way, by path: `bind` makes a socket
file, `connect` finds its listener by the file's inode (`ENOENT` with no
file, `ECONNREFUSED` with no listener), and once connected they pass
files as a socketpair does (Wine's processes to wineserver). A
`socketpair` is two Unix sockets, stream or seqpacket, connected at
once (`files.md` has the rest). An unnamed sender (a socketpair's end,
an unbound client) has an empty address in a receive. Abstract names,
datagrams, and the abstract name Linux binds an unbound socket to at
`listen` aren't there.

The VMM is the boundary, so it decides where the guest may go: the
internet only. Loopback and unspecified addresses answer `ECONNREFUSED`,
as a container's own localhost does with nothing listening, and
link-local (cloud metadata at 169.254.169.254), private, shared (CGNAT),
and broadcast addresses `ENETUNREACH` (an IPv4-mapped IPv6 address
counts as IPv4). Every connect and every send naming an address is
checked. (`Reach::AlsoHost` lets a test's guest reach a server on the
host's loopback.)

The interfaces are a container's on Docker's default network: `lo`
(127.0.0.1/8 and ::1) and `eth0` (172.17.0.2/16), which stands for the
host's network the VMM reaches. Programs find them over netlink, which
stays in the guest (`net/route.rs`): a `NETLINK_ROUTE` socket answers
the dumps of the interfaces (`RTM_GETLINK`) and of their addresses
(`RTM_GETADDR`) that glibc's `getifaddrs`, `if_nameindex`, and
getaddrinfo's `AI_ADDRCONFIG` make (Postfix lists the interfaces so), each
ending `NLMSG_DONE`, and anything else with an `EOPNOTSUPP` error (logged
as missing). The answers wait in a pipe, a message to a receive, so
`recvmsg` and poll work as on any socket. eth0 is there for
`AI_ADDRCONFIG`, which counts no loopback address: with lo alone,
resolving a name for IPv4 only would fail. With no IPv6 address but
::1, `AI_ADDRCONFIG` asks for IPv4 only (as in a Docker container;
before netlink, glibc assumed both). eth0's address is the guest's own,
as loopback's are: it binds, and a connect to it reaches a listener on
its port (programs that pick a non-loopback address from `getifaddrs`,
as gloo and MPI do, then listen there).

DNS is the program's own (libc reads `/etc/resolv.conf` and asks over
UDP), so it needs only that file: flattening puts one in place of the
image's, naming Docker's fallback resolvers, Google's 8.8.8.8 and
8.8.4.4. Docker copies the host's instead, but those are often private
addresses (a cloud network's resolver), which the policy would have to
let through; public ones need no exception, and every run, wherever
recorded, has the same file.

Open connections are host state, outside the VM: they won't survive a
fork of the VM (in the copy each answers `ECONNRESET`, and poll reports
it ready at once so the program finds out), and a replay never opens
them (the journal answers).
