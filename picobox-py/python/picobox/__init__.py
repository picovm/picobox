"""Run and branch Picobox environments via the local VM service."""
import os

from . import _client
from ._client import Env, Snapshot, Result, Ended, Error, Timeout, digest, gc, __version__


__all__ = [
    "Env", "Snapshot", "Result", "Error", "Ended", "Timeout",
    "run", "branch", "restore", "replay", "digest", "gc",
]


def _pbox():
    beside = os.path.join(os.path.dirname(__file__), "pbox")
    return beside if os.path.isfile(beside) else "pbox"


def branch(path, *, at=None):
    """Start directly from a checkpoint, or a journal at an index."""
    return _client.branch(_pbox(), os.fspath(path), at)


def restore(path):
    return _client.snapshot(_pbox(), os.fspath(path), None)


def replay(journal, *, at):
    return _client.snapshot(_pbox(), os.fspath(journal), at)


def run(image, args=(), *, memory=None, publish=True, journal=None, name=None,
        entrypoint=None, console=False, timeout=None):
    """Start a VM owned by this Python process."""
    return _client.run(_pbox(), image, args, None if memory is None else str(memory),
                       publish, None if journal is None else os.fspath(journal),
                       name, entrypoint, console, timeout)
