"""Run and branch Picobox environments via the local VM service."""
import json
import math
import os
import select
import signal
import socket
import struct
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import suppress
from dataclasses import dataclass
from pathlib import Path
from typing import Optional


class Error(RuntimeError):
    """A request failed."""


class Timeout(Error):
    """A startup or command exceeded its deadline."""


class _Deadline(Exception):
    """The poll deadline expired inside exec."""


class Ended(Error):
    """The environment or snapshot is gone."""


def _limit(timeout):
    if timeout is not None and (not math.isfinite(timeout) or timeout < 0):
        raise ValueError("timeout must be finite and nonnegative")
    return timeout


def _threads(pid):
    lines = ["; its threads:"]
    with suppress(OSError):
        for task in Path(f"/proc/{pid}/task").iterdir():
            fields = (task / "stat").read_text().rsplit(") ", 1)[1].split()
            wait = (task / "wchan").read_text()
            ticks = int(fields[11]) + int(fields[12])
            lines.append(f"{pid}/{task.name} {fields[0]} {wait} {ticks}")
    return "\n".join(lines)


def _command(owned):
    exe = Path(__file__).with_name("pbox")
    args = [exe if exe.exists() else "pbox", "api"]
    if owned:
        args.extend(["--end-with", str(os.getpid())])
    return args


def _failure(stderr):
    text = stderr.decode(errors="replace").strip()
    try:
        info = json.loads(text.splitlines()[-1])
    except (IndexError, ValueError):
        raise Error(text or "pbox ended without a reply") from None
    if info["errno"]:
        raise OSError(info["errno"], info["error"])
    raise (Ended if info["ended"] else Error)(info["error"])


def _api(op, *, data=b"", owned=False, home=None, **fields):
    line = json.dumps(dict(op=op, **fields)).encode() + b"\n"
    env = dict(os.environ, XDG_DATA_HOME=home) if home else None
    reply = subprocess.run(_command(owned), input=line + data, capture_output=True, env=env)
    if reply.returncode:
        _failure(reply.stderr)
    return reply.stdout


def digest(image):
    return _api("digest", image=image).decode().strip() or None


def gc(image):
    return int(_api("gc", image=image))


def _frame(kind, data=b""):
    return struct.pack("<cI", kind, len(data)) + data


def _address(name, suffix, home):
    if not name or "/" in name:
        raise ValueError("invalid environment name")
    if home is None:
        home = Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local/share").absolute()
    return home / "picobox" / "run" / (name + suffix)


@dataclass(frozen=True)
class Result:
    exit_code: int
    index: int
    stdout: bytes
    stderr: bytes
    instructions: Optional[int] = None

    def __repr__(self):
        def preview(data):
            return repr(data[:60]) + ("..." if len(data) > 60 else "")

        return (f"picobox.Result(exit_code={self.exit_code}, index={self.index}, "
                f"stdout={preview(self.stdout)}, stderr={preview(self.stderr)})")


def _request(argv, cwd, env, stdin, user, stat):
    if isinstance(argv, (str, bytes)):
        raise TypeError("argv must be a sequence of strings")
    variables = [k + "=" + v for k, v in sorted((env or {}).items())]
    strings = [cwd or "", user or "", *argv, *variables]
    if any("\0" in s for s in strings):
        raise ValueError("embedded NUL in command")
    prefix = struct.pack("<BII", 128 if stat else 0, len(argv), len(variables))
    command = _frame(b"x", prefix + ("\0".join(strings) + "\0").encode())
    if not stdin:
        yield command + _frame(b"i")
        return
    yield command
    chunk = 64 << 10
    for start in range(0, len(stdin), chunk):
        yield _frame(b"i", stdin[start:start + chunk])
    yield _frame(b"i")


def _exchange(sock, request, deadline, out, err):
    # A guest may fill stdout before it reads any stdin.
    sending = memoryview(next(request))
    sock.setblocking(False)
    poll = select.poll()
    poll.register(sock, select.POLLIN | select.POLLOUT)
    buffer = bytearray()
    while True:
        wait = None
        if deadline is not None:
            left = deadline - time.monotonic()
            if left <= 0:
                raise _Deadline
            wait = math.ceil(min(left, 86400) * 1000)
        for _, events in poll.poll(wait):
            if events & select.POLLOUT and sending:
                try:
                    sending = sending[sock.send(sending):]
                except BlockingIOError:
                    pass
                except BrokenPipeError:
                    # Early exit may leave unread input and a final reply.
                    poll.modify(sock, select.POLLIN)
                else:
                    if not sending:
                        sending = memoryview(next(request, b""))
                        if not sending:
                            poll.modify(sock, select.POLLIN)
            if not events & (select.POLLIN | select.POLLHUP | select.POLLERR):
                continue
            try:
                chunk = sock.recv(65536)
            except BlockingIOError:
                continue
            if not chunk:
                raise Ended("the command ended unfinished")
            buffer.extend(chunk)
            while len(buffer) >= 5:
                kind, size = struct.unpack_from("<cI", buffer)
                if len(buffer) < 5 + size:
                    break
                payload = buffer[5:5 + size]
                del buffer[:5 + size]
                if kind == b"e":
                    code, index = struct.unpack_from("<iQ", payload)
                    count = json.loads(payload[12:])["instructions"] if size > 12 else None
                    instructions = count["Counted"] if isinstance(count, dict) else None
                    return Result(code & 255, index, bytes(out), bytes(err), instructions)
                (err if kind == b"r" else out).extend(payload)


def _connect(handle, name):
    sock = socket.socket(socket.AF_UNIX)
    try:
        sock.connect(f"/proc/self/fd/{handle.fileno()}")
    except (FileNotFoundError, ConnectionRefusedError):
        sock.close()
        raise Ended(f"no such environment: {name}") from None
    return sock


def _reply(stream):
    head = stream.read(5)
    if not head:
        return None
    if len(head) != 5:
        raise Ended("incomplete server reply")
    tag, size = struct.unpack("<cI", head)
    body = stream.read(size)
    if len(body) != size:
        raise Ended("incomplete server reply")
    return tag, body.decode()


def _stop(sock, name, home):
    # SO_PEERPIDFD identifies this server even if its pid is reused.
    peer = sock.getsockopt(socket.SOL_SOCKET, getattr(socket, "SO_PEERPIDFD", 77))
    try:
        sock.sendall(_frame(b"s"))
        with sock.makefile("rb") as stream:
            sock.settimeout(10)
            try:
                taken = _reply(stream)
            except socket.timeout:
                with suppress(ProcessLookupError):
                    signal.pidfd_send_signal(peer, signal.SIGKILL)
                poll = select.poll()
                poll.register(peer, select.POLLIN)
                poll.poll()
                with suppress(Error, OSError):
                    _api("sweep", home=home)
                raise Error(f"{name} was killed; its journal may be cut short") from None
            sock.settimeout(None)
            if taken != (b"t", "") or _reply(stream) != (b"s", ""):
                raise Error(f"{name} failed to stop; its journal may be cut short")
    finally:
        os.close(peer)


class _Source:
    def __init__(self, name, *, server=None, owned=False, home=None):
        self._name = name
        path = _address(name, self._suffix, home)
        self._home = path.parents[2]
        # Keep the original socket alive across unlink and name reuse.
        try:
            self._handle = open(path, "rb", buffering=0, opener=lambda p, _: os.open(p, os.O_PATH))
        except FileNotFoundError:
            raise Ended(f"no such environment: {name}") from None
        self._server = server
        self._owner = os.getpid() if owned else None

    @property
    def name(self):
        return self._name

    @classmethod
    def open(cls, name):
        """Borrow a live name. Leaving the block keeps its server running."""
        return cls(name)

    def __repr__(self):
        return f"<picobox.{type(self).__name__} {self.name}>"

    def _owned(self):
        return self._owner == os.getpid()

    def _live(self):
        handle = getattr(self, "_handle", None)
        if handle is None:
            raise Ended(f"no such environment: {self.name}")
        return handle

    def _connect(self):
        return _connect(self._live(), self.name)

    def _made(self, kind, data=b""):
        with self._connect() as sock, sock.makefile("rb") as stream:
            sock.sendall(_frame(kind, data))
            while True:
                reply = _reply(stream)
                if reply is None:
                    break
                yield reply

    def branch(self):
        return self.branches(1)[0]

    def branches(self, n):
        """Create n independent environments at a single pause."""
        if not 0 < n <= 0xffffffff:
            raise ValueError("invalid branch count")
        # Collect all names before opening handles. If fds run out,
        # release partial handles and stop the copies one at a time.
        replies = list(self._made(b"b", struct.pack("<I", n)))
        names = [text for tag, text in replies if tag == b"m"]
        why = next((text for tag, text in replies if tag == b"r"), "missing reply")
        if len(names) == n:
            try:
                return [Env(name, owned=True, home=self._home) for name in names]
            except (OSError, Ended) as exc:
                why = str(exc)
        for name in names:
            with suppress(Error, OSError):
                Env(name, owned=True, home=self._home).stop()
        raise Error(f"the branch failed: {len(names)} of {n} copies made: {why}")

    def checkpoint(self, name):
        return Path(self._one(b"c", name.encode()))

    def _one(self, kind, data=b""):
        result = next(self._made(kind, data), None)
        if result is None:
            raise Error("the server ended without a reply")
        tag, text = result
        if tag != b"m":
            raise Error(text)
        return text

    def stop(self):
        if not self._owned():
            return
        # Only one concurrent stop gets the handle. Other operations
        # keep their own reference until their request is sent.
        handle = self.__dict__.pop("_handle", None)
        if handle is None:
            raise Ended(f"no such environment: {self.name}")
        try:
            with _connect(handle, self.name) as sock:
                _stop(sock, self.name, self._home)
        except BaseException:
            if self._server:
                self._server.kill()
            raise
        finally:
            if self._server:
                self._server.wait()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        with suppress(Ended):
            self.stop()

    def __del__(self):
        if hasattr(self, "_handle"):
            with suppress(Exception):
                self.stop()


class Snapshot(_Source):
    """A frozen state for repeated branches."""
    _suffix = ".snap"


class Env(_Source):
    """A live VM. Commands on the same VM run one at a time."""
    _suffix = ".sock"

    def exec(self, argv, *, cwd=None, env=None, stdin=None, timeout=None, user=None, stat=False):
        """Run argv and collect both output streams. A timeout stops this environment."""
        if timeout is not None and not self._owned():
            raise ValueError("timeout requires an environment owned by this process")
        deadline = None if timeout is None else time.monotonic() + _limit(timeout)
        request = _request(argv, cwd, env, stdin, user, stat)
        out, err = bytearray(), bytearray()
        try:
            with self._connect() as sock:
                return _exchange(sock, request, deadline, out, err)
        except _Deadline:
            threads = self._threads()
            try:
                self.stop()
            except (Error, OSError):
                pass
            failed = Timeout(f"Command timed out after {timeout} seconds{threads}")
        except ConnectionError:
            failed = Ended("the command ended unfinished")
        except BaseException as exc:
            exc.stdout, exc.stderr = bytes(out), bytes(err)
            raise
        failed.stdout, failed.stderr = bytes(out), bytes(err)
        raise failed

    def _threads(self):
        return _threads(self._server.pid) if self._server else ""

    def snapshot(self):
        return Snapshot(self._one(b"n"), owned=True, home=self._home)

    def _file(self, op, path, **fields):
        handle = self._live()
        inode = os.fstat(handle.fileno()).st_ino
        return _api(op, name=self.name, home=self._home, inode=inode, path=path, **fields)

    def upload(self, local, path):
        return int(self._file("upload", path, local=os.fspath(local)))

    def download(self, path, local):
        self._file("download", path, local=os.fspath(local))

    def write(self, path, data):
        return int(self._file("write", path, data=data))

    def read(self, path):
        return self._file("read", path)


def _saved(cls, path, at):
    op = "branch" if cls is Env else "snapshot"
    reply = _api(op, owned=True, path=os.fspath(path), at=at)
    return cls(reply.decode().strip(), owned=True)


def branch(path, *, at=None):
    """Start directly from a checkpoint, or a journal at an index."""
    return _saved(Env, path, at)


def restore(path):
    return _saved(Snapshot, path, None)


def replay(journal, *, at):
    return _saved(Snapshot, journal, at)


# Linux sends the parent-death signal when the spawning thread exits.
# Use a persistent thread even for calls from short-lived worker pools.
_spawners = {}


def _spawner():
    pid = os.getpid()
    if pid not in _spawners:
        # The pool starts its worker only after submit. Concurrent first
        # calls must both use the pool that stays alive.
        _spawners.setdefault(pid, ThreadPoolExecutor(max_workers=1))
    return _spawners[pid]


def _abandon(future):
    if future.exception() is None:
        process = future.result()
        process.kill()
        process.wait()


def run(image, args=(), *, memory=None, publish=True, journal=None, name=None,
        entrypoint=None, console=False, timeout=None):
    """Start a VM owned by this Python process."""
    limit = _limit(timeout)
    request = dict(op="run", image=image, args=args, publish=publish, name=name,
                   journal=None if journal is None else os.fspath(journal),
                   memory=None if memory is None else str(memory),
                   entrypoint=entrypoint, console=console)
    line = json.dumps(request).encode() + b"\n"
    client, child = socket.socketpair()
    with client, child, tempfile.TemporaryFile() as errors:
        pending = _spawner().submit(
            subprocess.Popen, _command(True), stdin=child, stdout=child, stderr=errors
        )
        try:
            server = pending.result()
        except BaseException:
            if not pending.cancel():
                pending.add_done_callback(_abandon)
            raise
        child.close()
        try:
            if limit == 0:
                raise socket.timeout
            client.settimeout(limit)
            client.sendall(line)
            with client.makefile("rb") as stream:
                ready = stream.read()
            if not ready:
                server.wait()
                errors.seek(0)
                _failure(errors.read())
            return Env(ready.decode().strip(), server=server, owned=True)
        except BaseException as exc:
            detail = _threads(server.pid) if isinstance(exc, socket.timeout) else None
            server.kill()
            server.wait()
            if detail:
                raise Timeout(f"pbox run passed {timeout:g} s{detail}") from None
            raise


def __getattr__(name):
    if name == "__version__":
        return _api("version").decode().strip()
    raise AttributeError(name)
