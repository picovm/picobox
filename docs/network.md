# The network

The guest has no TCP/IP stack and no virtual NIC. Instead, internet sockets are
proxied at the socket level: each connection is a byte channel backed by a real
host socket in the runtime, letting the host's TCP/IP stack handle the protocols.

- **Loopback stays inside the guest**: `127.0.0.1` and `::1` never reach the
  host's loopback services or other environments.
- **External addresses use the host network**: Any non-loopback address is
  reached as the host reaches it, unfiltered (see [design.md](design.md)'s
  Limits).
- **Published TCP listeners**: Guest TCP listeners are also bound on the host at
  `127.0.0.1` for foreground runs or the environment's own loopback
  address for `pbox create`, unless `--no-publish` is passed.

## Internet sockets (`socket.rs`, `inet.rs`, `picobox-runtime/src/live.rs`)

A socket's `State` (`socket.rs`) is one of two kinds:
1. **In-guest**: unconnected, listening, loopback TCP, Unix stream/seqpacket/datagram,
   socketpair, or route netlink.
2. **`Host`** (`inet.rs`'s `Inet`): an internet socket backed by a VMM channel.

Socket addresses are read once at `bind`/`connect` and returned verbatim.
Addresses longer than `sockaddr_storage` (128 bytes) return `EINVAL` at `bind`,
`connect`, and `sendto` (and are truncated at `sendmsg`). Non-internet
destinations on `sendto` fail in the kernel (`EAFNOSUPPORT` on IPv4, `EINVAL`
on IPv6).

### Protocols

Picobox supports **TCP**, **UDP**, and **ICMP/ICMPv6 ping datagram sockets**.
Raw sockets and other protocols return `EAFNOSUPPORT` and log missing.

- **ICMP ping sockets**: Dialed lazily on first send using a host ping socket
  (the host kernel sets echo IDs and checksums). The host's
  `net.ipv4.ping_group_range` must include `pbox`'s user (configured by
  `setup.sh`); otherwise the first send returns `EACCES`. Reply TTLs are not
  forwarded via `IP_RECVTTL` and read as `0`.
- **Network availability**: Every `pbox` run has network access by default.
  Reproducible runs replay their recorded journal rather than disabling the
  network.

### Channels, flow control, and connecting

Internet sockets communicate with the VMM over numbered channels using the
hypercalls in [vmm.md](vmm.md): `DIAL`, `SEND`, `RECV`, `POLL`, and `HANGUP`.
All calls except `POLL` complete immediately against the host socket, whose own
buffers perform flow control. The kernel buffers no payload bytes.

- **Sending**: Each `SEND` transfers up to 256 KiB (`MAX_SEND`) and returns what
  the host socket accepted (blocking or returning `EAGAIN` if full). `close`
  returns immediately while the host socket drains. `sendmsg` gathers iovecs up
  to `MAX_SEND`; `sendmmsg` handles up to 1,024 messages per call.
- **TCP connect**: Connects run asynchronously on the host. Non-blocking
  connects return `EINPROGRESS` (and `EALREADY` while pending); blocking
  connects wait via `POLL`. When `POLL` reports writable with no error or
  hangup, the socket transitions directly to connected. Otherwise the kernel
  queries completion with a second `DIAL`, which checks `TCP_INFO` first so a
  connection that was established, wrote data, and then reset still delivers its
  buffered data before the reset.
- **UDP connect & dial**: `connect` on an undialed UDP socket only records the
  peer address locally (avoiding syscalls during `getaddrinfo` address sorting).
  The host channel is dialed on first send—or re-connected on a subsequent
  `connect`—so `ECONNREFUSED` is delivered on the next call. Connecting to
  `AF_UNSPEC` dissolves the host association.

### Receiving and edge-triggered polling

- **Streams**: `read`/`recv`/`recvmsg` loop `RECV` calls (up to `MAX_RECV` per
  chunk) while each chunk returns full, draining available bytes so
  edge-triggered runtimes do not mistake a chunk boundary for an empty socket.
  Connection errors are delivered once after all prior buffered bytes;
  subsequent reads return EOF and sends return `EPIPE`.
- **Datagrams**: One `RECV` reads one datagram and returns the sender address.
- **Flags**: `MSG_PEEK` is forwarded to the host (and supported on in-guest
  sockets via `pipe::PipeEnds::recv`). `MSG_TRUNC` is not forwarded on host
  datagrams; `MSG_WAITALL`, `MSG_OOB`, and `MSG_ERRQUEUE` are ignored and logged
  as missing.
- **Unconnected streams**: Return `ENOTCONN` on receive, `EPIPE` on send, and
  poll as `POLLHUP | POLLOUT` (`socket::ready`).
- **`EPOLLET` edges**: The VMM monitors every host socket in an edge-triggered
  host `epoll` and sets `EDGE` in `POLL` responses whenever new activity arrives
  (bytes, datagrams, send room, or errors). The kernel assigns each `EDGE` a
  monotonic sequence number (`inet::EDGES`), wakes waiters, and re-triggers
  `EPOLLET` entries whenever a socket's number advances. Because `EDGE` is part
  of the journaled `POLL` response, replays reproduce identical edges.

### Polling, limits, and options

- **Batched readiness**: `poll`, `select`, and `epoll_wait` issue a single
  non-blocking `POLL` (`poll_ready`) covering all inspected host channels,
  requesting only the events (`POLLIN`/`POLLOUT`) the caller asked for. When no
  thread is runnable, `inet::poll_host` issues a blocking `POLL` for all
  awaited channels up to the earliest timeout.
- **Channel cap**: One `POLL` carries up to 8,191 channels (`CONTROL` plus 8,190
  dialed sockets). Exceeding this limit returns `EADDRNOTAVAIL` and logs
  missing.
- **Socket options**: Every host TCP stream has `TCP_NODELAY` enabled
  (`live.rs`'s `NODELAY`) to avoid 40 ms delayed-ACK stalls. Guest `setsockopt`
  calls are stored locally without reaching the host; benign options
  (`TCP_NODELAY`, `SO_REUSEADDR`, `IPV6_V6ONLY`, `SO_RCVBUF`, `SO_SNDBUF`,
  `IP_TOS`, `SO_PASSCRED`) are accepted silently, while others (including
  `SO_RCVTIMEO` and `SO_SNDTIMEO`) are logged as missing once. `getsockopt`
  returns stored values, `SO_TYPE`, `SO_ERROR`, `SO_SNDBUF` (default 64 KiB),
  `SO_PEERCRED`, or `0` (logged as missing) for others.

## Loopback and host publishing

### In-guest loopback

Binding is allowed on loopback (`127.0.0.1`, `::1`), `eth0`'s address, or the
wildcard address (other addresses return `EADDRNOTAVAIL`). Ephemeral port `0`
allocates sequentially from `32768`–`60999` per family and type without
immediately reusing closed ports.

Connecting to a listening port on `127.0.0.1`, `::1`, or the wildcard address
connects inside the guest over a pair of pipes (an IPv4 connect matches an IPv6
listener if no IPv4 listener exists). If nothing is listening, `connect`
immediately returns `ECONNREFUSED`.

Listener queues hold `backlog + 1` entries (backlog capped at `4096`). When
full, blocking connects wait for an `accept` or close, non-blocking Unix
connects return `EAGAIN`, and non-blocking TCP connects enqueue anyway.

### Host-published listeners

Listening on an internet TCP socket also opens a listener on the host at the
environment's loopback address (forwarding the port regardless of the guest bind
address):
- With `--no-publish`, the host refuses with `EACCES` and the listener remains
  guest-only (unlogged).
- If the host port is already taken (`EADDRINUSE`), the listener remains
  guest-only (logged as missing).
- A VM may hold at most 64 host listeners (`MAX_LISTENERS`); further listens
  return `EMFILE`.
- `accept` drains the in-guest queue before the host queue, journaling host
  accepts for replay. If `accept` runs out of fds (`EMFILE`) or channels
  (`ENFILE`), the accepted connection is dropped so the server's poll loop does
  not spin.

### Addresses on the host

Foreground runs share `127.0.0.1`. When a port is occupied, connecting to
that host port still reaches the previous listener.

With publishing enabled, each `pbox create` and each branch claims an unused address in
`127.0.81.1`–`127.0.255.255` (`reserve_address`), trying first one its
process's pid picks, so about one bind whatever the environments
listening; `pbox ps` and the environment's record say which. The
environment process reserves its address by holding a host UDP socket on port
`65535`, which is released automatically on exit.

Because published listeners bind to the host's loopback, any local user on the
host can reach them. On shared machines, use `--no-publish` with `run` or `create` to keep listeners guest-only.

Branches inherit the publish setting, including through `save`, `load` and
`--at`. If address allocation fails in a branch, its own branches can
still try again.

With publishing enabled, a live copy claims its own host address and
re-listens on every port the original was listening on before resuming. If a
port cannot be bound, the branch continues with that listener guest-only and
reports `port P isn't reachable in the copy: <error>` in its record and on
`pbox branch`'s stderr. Snapshots from checkpoints or journals
do not re-create host listeners; existing listeners continue
guest-only after `POLL` reports their host channel gone, or an `accept` gets
`ECONNRESET` from it: that `accept` lets the host listener go and then waits
on the guest's queue (`EAGAIN` if non-blocking), so the program never sees
`ECONNRESET`.

### UDP bind and routing limits

UDP binds are tracked locally (`getsockname` returns the bound address), while
sends and receives use an ephemeral host port. Guest-to-guest UDP is not
supported (logged as missing), and sending a datagram to the guest's own
addresses (loopback, wildcard, or `eth0`) returns `EPERM` so it cannot reach
the host's loopback.

The init layer (picobox-oci's `ours`) installs `/etc/hosts` mapping `localhost` and
`picobox` to the guest's address.

## Unix domain sockets

### Stream and seqpacket sockets

Unix stream and seqpacket sockets bind to filesystem paths (`bind` creates a
socket file; `connect` resolves the listener by `Vnode`, returning `ENOENT` if
missing or `ECONNREFUSED` if no listener; `open` returns `ENXIO`). Connected
sockets transfer data and `SCM_RIGHTS` file descriptors like `socketpair`
([files.md](files.md)).

Abstract names (leading NUL byte) live in a separate namespace (`NAMES`,
`Name::Abstract`) across all socket types. Duplicate binds fail with
`EADDRINUSE` while the socket lives; autobind on `listen` is not implemented.
Unnamed senders report an empty address on receive. Addresses longer than
`sockaddr_un` return `EINVAL`.

### Datagram sockets

A Unix datagram socket is backed by a packet pipe (`pipe::PipeEnds` with
`Pipe::datagram`):
- Each receive consumes one datagram and discards any tail that does not fit
  (`MSG_TRUNC` reports the full length, including on `MSG_PEEK`; `recvmsg` sets
  `MSG_TRUNC` in `msg_flags` on truncation).
- `bind` registers the socket by path; `connect` only records the destination
  path, which is resolved on each send.
- Sending checks the local write-shutdown state (`EPIPE`), target existence
  (`ENOENT`), listener presence or read shutdown (`ECONNREFUSED`, no `SIGPIPE`),
  type mismatch (`EPROTOTYPE`), and missing destination (`ENOTCONN`).
- Sending to a full queue blocks on the target pipe's write side (woken on
  receive). Datagram sockets always poll writable.
- Sender addresses are not stored; receives report an unnamed sender (logged as
  missing when the sender was bound).

## Network devices and DNS (`netdev.rs`)

### Route netlink and device queries

`AF_NETLINK` supports `NETLINK_ROUTE` sockets (`netdev.rs`); other netlink
protocols return `EPROTONOSUPPORT`. Requests (`RTM_GETLINK`, `RTM_GETADDR`,
`RTM_GETROUTE`) are answered with canned dumps captured from a Docker container
(`rtm_getlink.bin`, `rtm_getaddr.bin`, `rtm_getroute.bin` in
`picobox-kernel/data/`, regenerated by `data/make.sh`) with sequence numbers
patched in:
- Interfaces: `lo` (`127.0.0.1/8`, index 1) and `eth0` (`172.17.0.2/16`,
  index 2).
- IPv6 dumps are empty, so glibc's `AI_ADDRCONFIG` uses IPv4 only.
- Other netlink requests return `NLMSG_ERROR` with `EOPNOTSUPP` (logged as
  missing).

The init layer also provides static `/proc/net/dev` and `/proc/net/route`
(gateway `172.17.0.1`). Socket device ioctls (`device_ioctl`) answer
`SIOCGIFCONF`, `SIOCGIFFLAGS`, `SIOCGIFINDEX`, `SIOCGIFNETMASK`, and
`SIOCGIFBRDADDR` for `lo` and `eth0` (`ENODEV` for others; unsupported ioctls
like MAC/MTU return `ENOTTY` and log missing).

### DNS

Programs resolve names directly via libc reading `/etc/resolv.conf` over UDP.
The init layer replaces any image `/etc/resolv.conf` with Google's public
resolvers (`8.8.8.8` and `8.8.4.4`) so every environment has identical,
portable DNS configuration rather than relying on private host resolvers.

## Branching and replay

Open host connections live outside the VM and do not survive a branch:
- In the branched copy, any operation on an inherited host channel other than
  `DIAL` returns `ECONNRESET`.
- `POLL` immediately reports the channel ready for awaited events (including
  `EDGE`) along with `POLLNVAL`, marking the channel `gone` in the kernel so
  in-progress connects fail cleanly and `EPOLLET` readers wake once to observe
  the reset without re-dialing.
- UDP sockets re-dial a fresh host channel on their next send, allowing
  resolver retries to succeed.

During replay, the VMM never opens host sockets; all network hypercalls are
answered directly from the recorded journal.
