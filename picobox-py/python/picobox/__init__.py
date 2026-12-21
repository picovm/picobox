"""Run commands and branch local Picobox environments."""
import os

from . import _client
from ._client import Env, Snapshot, Result, Ended, Error, Timeout, VERSION as __version__


__all__ = [
    "Env", "Snapshot", "Result", "Error", "Ended", "Timeout",
    "IMAGE_CMD", "create", "run", "branch", "snapshot",
]


# No argument override: let the image supply its CMD.
IMAGE_CMD = ()


def _pbox():
    beside = os.path.join(os.path.dirname(__file__), "pbox")
    return beside if os.path.isfile(beside) else "pbox"


def branch(path, *, at=None):
    """Start directly from a checkpoint, or a journal at an index."""
    return _client.branch(_pbox(), os.fspath(path), at)


def snapshot(path, *, at=None):
    """Keep a checkpoint or journal position frozen for repeated branches."""
    return _client.snapshot(_pbox(), os.fspath(path), at)


def run(image, args=(), *, stdin=None, memory=None, journal=None, entrypoint=None, timeout=None):
    """Run one command to completion and return its exit code and output."""
    import signal
    import subprocess

    # subprocess reports success when the kernel discards the child status.
    if signal.getsignal(signal.SIGCHLD) == signal.SIG_IGN:
        raise Error("run requires an exit status; SIGCHLD is ignored")

    if not isinstance(image, str) or image.startswith("-"):
        raise ValueError("expected an image name")
    if isinstance(args, (str, bytes)):
        raise TypeError("args must be a sequence of arguments")
    cmd = [_pbox(), "run"]
    if stdin is not None:
        cmd.append("-i")
    if memory is not None:
        cmd.extend(["-m", str(memory)])
    if journal is not None:
        cmd.extend(["--journal", os.fspath(journal)])
    if entrypoint is not None:
        cmd.extend(["--entrypoint", entrypoint])
    try:
        ran = subprocess.run([*cmd, image, *args], input=stdin, capture_output=True, timeout=timeout)
    except subprocess.TimeoutExpired as e:
        error = Timeout(f"Command timed out after {timeout} seconds")
        error.stdout = e.stdout or b""
        error.stderr = e.stderr or b""
        raise error from None
    return Result(ran.returncode, ran.stdout, ran.stderr)


def create(image, *, command=None, memory=None, publish=True, journal=None, name=None,
           console=False, timeout=None):
    """Create an idle environment by default.

    An empty sequence (IMAGE_CMD) runs the image defaults. A nonempty
    sequence replaces CMD and preserves the image entrypoint.
    """
    return _client.create(_pbox(), image, command, None if memory is None else str(memory),
                          publish, None if journal is None else os.fspath(journal),
                          name, console, timeout)
