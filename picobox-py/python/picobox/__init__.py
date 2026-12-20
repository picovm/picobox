"""Run and branch Picobox environments via the local VM service."""
import json
import os
import subprocess
from contextlib import suppress
from dataclasses import dataclass
from pathlib import Path
from typing import Optional

from ._client import Ended, Error, Handle as _Handle, Timeout


__all__ = [
    "Env", "Snapshot", "Result", "Error", "Ended", "Timeout",
    "run", "branch", "restore", "replay", "digest", "gc",
]


def _pbox():
    beside = Path(__file__).with_name("pbox")
    return beside if beside.exists() else "pbox"


def _api(op, **fields):
    """The reply of a request that starts nothing."""
    line = json.dumps(dict(op=op, **fields)).encode() + b"\n"
    reply = subprocess.run([_pbox(), "api"], input=line, capture_output=True)
    if reply.returncode:
        raise Error(reply.stderr.decode(errors="replace").strip())
    return reply.stdout


def _start(cls, op, timeout=None, **fields):
    """A server that ends with this process."""
    return cls(_Handle.start(_pbox(), json.dumps(dict(op=op, **fields)), timeout))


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
    def __init__(self, handle):
        self._handle = handle

    @classmethod
    def open(cls, name):
        """Borrow a server by name. Leaving the block keeps it running."""
        return cls(_Handle(name, cls is Snapshot))

    @property
    def name(self):
        return self._handle.name

    def __repr__(self):
        return f"<picobox.{type(self).__name__} {self.name}>"

    def branch(self):
        return self.branches(1)[0]

    def branches(self, n):
        """Create n independent environments at a single pause."""
        if not 0 < n <= 0xffffffff:
            raise ValueError("invalid branch count")
        return [Env(copy) for copy in self._handle.branches(n)]

    def checkpoint(self, name):
        return self._handle.checkpoint(name)

    def stop(self):
        """End it, if this process made it."""
        if self._handle.owned:
            self._handle.stop()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        with suppress(Ended):
            self.stop()


class Snapshot(_Source):
    """A frozen state for repeated branches."""


class Env(_Source):
    """A live VM. Commands on the same VM run one at a time."""

    def exec(self, argv, *, cwd=None, env=None, stdin=None, timeout=None, user=None, stat=False):
        """Run argv and collect both output streams. A timeout stops this environment."""
        if timeout is not None and not self._handle.owned:
            raise ValueError("timeout requires an environment owned by this process")
        if isinstance(argv, (str, bytes)):
            raise TypeError("argv must be a sequence of strings")
        variables = [k + "=" + v for k, v in sorted((env or {}).items())]
        command = (argv, cwd or "", user or "", variables)
        return Result(*self._handle.exec(command, stdin, timeout, stat))

    def snapshot(self):
        return Snapshot(self._handle.snapshot())

    def upload(self, local, path):
        return self._handle.upload(local, path)

    def download(self, path, local):
        self._handle.download(path, local)

    def write(self, path, data):
        return self._handle.write(path, data)

    def read(self, path):
        return self._handle.read(path)


def branch(path, *, at=None):
    """Start directly from a checkpoint, or a journal at an index."""
    return _start(Env, "branch", path=os.fspath(path), at=at)


def restore(path):
    return _start(Snapshot, "snapshot", path=os.fspath(path))


def replay(journal, *, at):
    return _start(Snapshot, "snapshot", path=os.fspath(journal), at=at)


def run(image, args=(), *, memory=None, publish=True, journal=None, name=None,
        entrypoint=None, console=False, timeout=None):
    """Start a VM owned by this Python process."""
    return _start(Env, "run", timeout, image=image, args=args, publish=publish, name=name,
                  journal=None if journal is None else os.fspath(journal),
                  memory=None if memory is None else str(memory),
                  entrypoint=entrypoint, console=console)


def __getattr__(name):
    if name == "__version__":
        return _api("version").decode().strip()
    raise AttributeError(name)
