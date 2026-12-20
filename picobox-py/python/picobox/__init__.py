"""Run and branch Picobox environments via the local VM service."""
import json
import math
import os
import socket
import subprocess
import tempfile
from concurrent.futures import ThreadPoolExecutor
from contextlib import suppress
from dataclasses import dataclass
from pathlib import Path
from typing import Optional

from ._client import Ended, Error, Handle as _Handle, Timeout


__all__ = [
    "Env", "Snapshot", "Result", "Error", "Ended", "Timeout",
    "run", "branch", "restore", "replay", "digest", "gc",
]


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
    raise Error(text or "pbox ended without a reply")


def _api(op, *, owned=False, **fields):
    line = json.dumps(dict(op=op, **fields)).encode() + b"\n"
    reply = subprocess.run(_command(owned), input=line, capture_output=True)
    if reply.returncode:
        _failure(reply.stderr)
    return reply.stdout


def digest(image):
    return _api("digest", image=image).decode().strip() or None


def gc(image):
    return int(_api("gc", image=image))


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


class _Source:
    def __init__(self, handle, *, server=None, owned=False):
        self._handle = handle
        self._name = handle.name
        self._server = server
        self._owner = os.getpid() if owned else None

    @classmethod
    def open(cls, name):
        """Borrow a server by name. Leaving the block keeps it running."""
        return cls(_Handle(name, cls is Snapshot))

    @property
    def name(self):
        return self._name

    def __repr__(self):
        return f"<picobox.{type(self).__name__} {self.name}>"

    def _owned(self):
        return self._owner == os.getpid()

    def _live(self):
        handle = getattr(self, "_handle", None)
        if handle is None:
            raise Ended(f"no such environment: {self.name}")
        return handle

    def branch(self):
        return self.branches(1)[0]

    def branches(self, n):
        """Create n independent environments at a single pause."""
        if not 0 < n <= 0xffffffff:
            raise ValueError("invalid branch count")
        return [Env(copy, owned=True) for copy in self._live().branches(n)]

    def checkpoint(self, name):
        return self._live().checkpoint(name)

    def stop(self):
        if not self._owned():
            return
        # Only one concurrent stop gets the handle. Other operations
        # keep their own reference until their request is sent.
        handle = self.__dict__.pop("_handle", None)
        if handle is None:
            raise Ended(f"no such environment: {self.name}")
        try:
            handle.stop()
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


class Env(_Source):
    """A live VM. Commands on the same VM run one at a time."""

    def exec(self, argv, *, cwd=None, env=None, stdin=None, timeout=None, user=None, stat=False):
        """Run argv and collect both output streams. A timeout stops this environment."""
        if timeout is not None and not self._owned():
            raise ValueError("timeout requires an environment owned by this process")
        if isinstance(argv, (str, bytes)):
            raise TypeError("argv must be a sequence of strings")
        variables = [k + "=" + v for k, v in sorted((env or {}).items())]
        command = (argv, cwd or "", user or "", variables)
        try:
            return Result(*self._live().exec(command, stdin, _limit(timeout), stat))
        except Timeout as e:
            detail = _threads(self._server.pid) if self._server else ""
            with suppress(Error, OSError):
                self.stop()
            e.args = (f"Command timed out after {timeout} seconds{detail}",)
            raise
        except Ended as e:
            if not hasattr(e, "stdout"):
                e.stdout = e.stderr = b""
            raise

    def snapshot(self):
        return Snapshot(self._live().snapshot(), owned=True)

    def upload(self, local, path):
        return self._live().upload(local, path)

    def download(self, path, local):
        self._live().download(path, local)

    def write(self, path, data):
        return self._live().write(path, data)

    def read(self, path):
        return self._live().read(path)


def _saved(cls, path, at):
    op = "branch" if cls is Env else "snapshot"
    reply = _api(op, owned=True, path=os.fspath(path), at=at)
    return cls(_Handle(reply.decode().strip(), cls is Snapshot), owned=True)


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
            return Env(_Handle(ready.decode().strip(), False), server=server, owned=True)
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
