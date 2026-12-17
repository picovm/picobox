"""picobox in pure Python: `Env` and `Snapshot`, clients of the API
socket `pbox` serves (docs/environments.md, "The VM API"), with no Rust.
A start spawns `pbox`; everything else is a request on the socket, on
the caller's thread. A prototype of the binding's API (picobox-py/src/lib.rs
says what each call does); the wire format is written here a second time,
after picobox-runtime's env/protocol.rs and picobox-abi's control.rs."""

import errno as _errno
import io
import json
import os
import queue
import select
import shutil
import signal
import socket
import struct
import subprocess
import tarfile
import threading
import time
from pathlib import Path
from stat import S_ISDIR, S_ISLNK, S_ISREG

__all__ = ["Ended", "Env", "Error", "Result", "Snapshot", "Timeout"]
__all__ += ["__version__", "digest", "gc", "ps", "replay", "restore", "run"]

# Messages: a type byte, a u32 length, the payload (picobox-abi's control.rs).
HEAD = struct.Struct("<BI")
EXEC, STDIN, MOST_STDIN, COUNTED = b"x"[0], b"i"[0], 64 << 10, 1 << 7
BRANCH, SNAPSHOT, CHECKPOINT, STOP = b"b", b"k", b"c", b"s"
STDERR, EXITED, TAKEN, STOPPED, WRITTEN = b"e"[0], b"x"[0], b"t"[0], b"s"[0], b"w"[0]
INIT = "/pbox-init"
INIT = "/pbox-init"
TAKEN_WITHIN = 10  # seconds `stop` waits for the server to take it
SO_PEERPIDFD = 77
REPR_BYTES = 60


class Error(RuntimeError):
    """A start that failed, a journal that diverged, or an environment's end."""


class Ended(Error):
    """An environment or snapshot not there, or one that ended mid-command."""


class Timeout(Error):
    """A command past its timeout, which ended its environment."""


class Result:
    """A command's output, errors, exit code, journal index and count."""

    __slots__ = ("stdout", "stderr", "exit_code", "index", "instructions")

    def __init__(self, stdout, stderr, exit_code, index, instructions):
        self.stdout, self.stderr, self.exit_code = stdout, stderr, exit_code
        self.index, self.instructions = index, instructions

    def __repr__(self):
        def start(b):
            return repr(b[:REPR_BYTES]) + ("..." if len(b) > REPR_BYTES else "")

        return (f"picobox.Result(exit_code={self.exit_code}, index={self.index}, "
                f"stdout={start(self.stdout)}, stderr={start(self.stderr)})")


def _data():
    share = os.environ.get("XDG_DATA_HOME") or os.path.join(os.environ["HOME"], ".local/share")
    return Path(share, "picobox")


def _pbox():
    beside = Path(__file__).with_name("pbox")
    return str(beside) if beside.exists() else "pbox"


def _socket(name, kind):
    path = _data() / "run" / f"{name}.{kind}"
    if not path.exists():
        raise Ended(f"no such environment: {name}")
    return path


def _remove_with_record(path):
    try:
        path.with_suffix(".json").unlink()
        path.unlink()
    except FileNotFoundError:
        pass


def _connect(path):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        s.connect(str(path))
    except (FileNotFoundError, ConnectionRefusedError) as e:
        s.close()
        if isinstance(e, ConnectionRefusedError):  # its server killed
            _remove_with_record(path)
        raise Ended(f"no such environment: {path.stem}") from None
    return s


def _ask(path, kind, payload=b""):
    s = _connect(path)
    s.sendall(HEAD.pack(kind[0], len(payload)) + payload)
    s.shutdown(socket.SHUT_WR)
    return s


def _read_all(s):
    with s:
        parts = []
        while part := s.recv(1 << 16):
            parts.append(part)
        return b"".join(parts)


def _messages(data):
    at = 0
    while at + HEAD.size <= len(data):
        kind, n = HEAD.unpack_from(data, at)
        yield kind, data[at + HEAD.size:at + HEAD.size + n]
        at += HEAD.size + n


def _read_exact(f, n):
    data = f.read(n)
    if len(data) != n:
        raise Ended("the command ended unfinished")
    return data


def _branches(path, copies):
    if copies == 0:
        raise OSError(_errno.EINVAL, "a branch of no copies")
    names = _read_all(_ask(path, BRANCH, struct.pack("<I", copies))).decode().splitlines()
    made = [Env(path.with_name(f"{name}.sock"), owner=os.getpid()) for name in names]
    if len(made) < copies:
        for env in made:
            env._end()
        raise Error(f"the branch failed: {len(made)} of {copies} copies made")
    return made


def _checkpoint(path, name):
    taken, why = None, "the checkpoint failed"
    for kind, payload in _messages(_read_all(_ask(path, CHECKPOINT, name.encode()))):
        if kind == TAKEN:
            taken = Path(os.fsdecode(payload))
        elif kind == WRITTEN:
            return taken
        elif kind == STDERR:
            why = payload.decode(errors="replace")
    if taken:
        taken.unlink(missing_ok=True)
    raise Error(why)


def _stop(path):
    """End the environment or snapshot at `path`, as the runtime's `stop`."""
    s = _ask(path, STOP)
    with s:
        server = s.getsockopt(socket.SOL_SOCKET, SO_PEERPIDFD)
        try:
            s.settimeout(TAKEN_WITHIN)
            f = s.makefile("rb")
            if len(f.read(HEAD.size)) < HEAD.size:
                raise Ended(f"no such environment: {path.stem}")
            s.settimeout(None)
            if f.read(HEAD.size)[:1] != STOP:
                raise Error(f"{path.stem} failed as it stopped: its journal, if any, is cut short")
        except TimeoutError:
            signal.pidfd_send_signal(server, signal.SIGKILL)
            select.select([server], [], [])  # readable once it has exited
            _remove_with_record(path)
            raise Error(f"{path.stem} didn't take the stop within {TAKEN_WITHIN} s and was "
                        "killed; its journal may be cut short") from None
        finally:
            os.close(server)


def _threads(pid):
    said = "; its threads:"
    for tid in sorted(os.listdir(f"/proc/{pid}/task")) if os.path.exists(f"/proc/{pid}") else []:
        try:
            stat = Path(f"/proc/{pid}/task/{tid}/stat").read_text()
            wait = Path(f"/proc/{pid}/task/{tid}/wchan").read_text()
        except OSError:
            continue
        fields = stat.rsplit(") ", 1)[1].split(" ")
        said += f"\n{pid}/{tid} {fields[0]} {wait} {int(fields[11]) + int(fields[12])}"
    return said


def _failed(tool, code, stderr):
    said = stderr.decode(errors="replace").rstrip()
    why = f"{tool} failed ({code}): {said}"
    number = said.rsplit(": errno ", 1)[-1] if ": errno " in said else ""
    return OSError(int(number), why) if number.isdigit() else Error(why)



class Env:
    """A live environment: commands, copies, and its end."""

    def __init__(self, path, server=None, owner=None):
        # `owner`: the pid that stops it when dropped (none: `open`'s, `detach`'s).
        self._path, self._server, self._owner = path, server, owner

    @staticmethod
    def open(name):
        return Env(_socket(name, "sock"))

    @property
    def name(self):
        return self._path.stem

    def __repr__(self):
        return f"<picobox.Env {self.name}>"

    def exec(self, argv, *, cwd=None, env=None, stdin=None, timeout=None, user=None, stat=False):
        strings = [cwd or "", str(user) if user is not None else "", *argv]
        strings += [f"{k}={v}" for k, v in sorted((env or {}).items())]
        if any("\0" in s for s in strings):
            raise OSError(_errno.EINVAL, "a NUL in an argument")
        packed = b"".join(s.encode() + b"\0" for s in strings)
        payload = struct.pack("<BII", COUNTED if stat else 0, len(argv), len(env or {})) + packed
        deadline = None if timeout is None else time.monotonic() + timeout
        out, err = [], []  # chunks, joined once
        try:
            return self._exec(HEAD.pack(EXEC, len(payload)) + payload, stdin, deadline, out, err)
        except TimeoutError:
            threads = _threads(self._server.pid) if self._server else ""
            self._end(quiet=True)
            raised = Timeout(f"Command timed out after {timeout} seconds{threads}")
        except BaseException as e:  # Ended, KeyboardInterrupt, ...
            raised = e
        try:
            raised.stdout, raised.stderr = b"".join(out), b"".join(err)
        except AttributeError:
            pass
        raise raised

    def _exec(self, request, stdin, deadline, out, err):
        s = _connect(self._path)
        try:
            return self._replies(s, request, stdin, deadline, out, err)
        except (BrokenPipeError, ConnectionResetError):
            raise Ended("the command ended unfinished") from None
        finally:  # a hang-up, the stdin thread's copy too: it ends the command
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            s.close()

    def _replies(self, s, request, stdin, deadline, out, err):
        if stdin:
            s.sendall(request)
            threading.Thread(target=_send_stdin, args=(s.dup(), stdin), daemon=True).start()
        else:
            s.sendall(request + HEAD.pack(STDIN, 0))
        f = s.makefile("rb")
        while True:
            if deadline is not None:
                left = deadline - time.monotonic()
                if left <= 0:
                    raise TimeoutError
                s.settimeout(left)
            kind, n = HEAD.unpack(_read_exact(f, HEAD.size))
            payload = _read_exact(f, n)
            if kind == EXITED:
                code, index = struct.unpack_from("<iQ", payload)
                counts = json.loads(payload[12:]) if len(payload) > 12 else {}
                counted = counts.get("instructions")
                counted = counted.get("Counted") if isinstance(counted, dict) else None
                return Result(b"".join(out), b"".join(err), code & 0xFF, index, counted)
            (err if kind == STDERR else out).append(payload)

    def _tool(self, argv, stdin=None):
        """Init's tool `argv` (`dump` or `load`, a tar each) as root: its result."""
        request = [INIT, *argv]
        payload = struct.pack("<BII", 0, len(request), 0)
        payload += b"".join(s.encode() + b"\0" for s in ["/", "0", *request])
        r = self._exec(HEAD.pack(EXEC, len(payload)) + payload, stdin, None, [], [])
        if r.exit_code != 0:
            raise _failed(argv[0], r.exit_code, r.stderr)
        return r

    def upload(self, local, path):
        own = os.path.basename(os.fspath(local))
        local = os.path.realpath(local)
        tar, skipped = io.BytesIO(), []
        with tarfile.open(fileobj=tar, mode="w", format=tarfile.GNU_FORMAT) as packed:
            _pack(packed, local, "." if os.path.isdir(local) else own, skipped)
        at = self._tool(["load", path], tar.getvalue()).index
        if skipped:
            raise Error(f"skipped, not a file, directory or symlink: {', '.join(skipped)}")
        return at

    def download(self, path, local):
        _unpack(io.BytesIO(self._tool(["dump", path]).stdout), Path(local))

    def write(self, path, data):
        name = path.rsplit("/", 1)[-1]
        if not name:
            raise Error(f"{path}: names no file")
        tar = io.BytesIO()
        with tarfile.open(fileobj=tar, mode="w", format=tarfile.GNU_FORMAT) as packed:
            file = tarfile.TarInfo(name)
            file.mode, file.mtime, file.size = 0o644, int(time.time()), len(data)
            packed.addfile(file, io.BytesIO(data))
        return self._tool(["load", path], tar.getvalue()).index

    def read(self, path):
        if path.startswith(("/proc/", "/sys/")):
            raise Error(f"{path}: the kernel's, read it with the image's cat")
        with tarfile.open(fileobj=io.BytesIO(self._tool(["dump", path]).stdout)) as tar:
            file = tar.next()
            if file is None or not file.isfile():
                raise Error(f"{path}: not a file")
            return tar.extractfile(file).read()

    def branch(self):
        return _branches(self._path, 1)[0]

    def branches(self, copies):
        return _branches(self._path, copies)

    def snapshot(self):
        name = _read_all(_ask(self._path, SNAPSHOT)).decode().strip()
        if not name:
            raise Error("the snapshot failed")
        return Snapshot(self._path.with_name(f"{name}.snap"))

    def checkpoint(self, name):
        snapshot = self.snapshot()
        try:
            return snapshot.checkpoint(name)
        finally:
            snapshot.stop()

    def stop(self):
        self._end()

    def _end(self, quiet=False):
        """Stop it, its server killed if the stop fails, then reaped;
        nothing in a process forked from the one that made it."""
        if self._owner not in (None, os.getpid()):
            return
        try:
            _stop(self._path)
        except Exception:
            if self._server:
                self._server.kill()
            if not quiet:
                raise
        finally:
            if self._server:
                self._server.wait()

    def __enter__(self):
        return self

    def __exit__(self, _kind, _value, _traceback):
        try:
            self._end()
        except Ended:
            pass
        return False

    def __del__(self):
        if self._owner == os.getpid():
            try:
                self._end(quiet=True)
            except BaseException:
                pass


def _send_stdin(s, stdin):
    """`stdin` in STDIN messages, an empty one last, until the command
    stops taking it."""
    buf, view = bytearray(HEAD.size + MOST_STDIN), memoryview(stdin)
    with s:
        try:
            for at in range(0, len(stdin), MOST_STDIN):
                chunk = view[at:at + MOST_STDIN]
                HEAD.pack_into(buf, 0, STDIN, len(chunk))
                buf[HEAD.size:HEAD.size + len(chunk)] = chunk
                s.sendall(memoryview(buf)[:HEAD.size + len(chunk)])
            s.sendall(HEAD.pack(STDIN, 0))
        except OSError:
            pass


class _Entry(tarfile.TarInfo):
    """A tar entry whose directory's name has no trailing `/`, as init's
    `load` takes a directory's tar by its first entry, `.`."""

    def get_info(self):
        info = super().get_info()
        if info["type"] == tarfile.DIRTYPE:
            info["name"] = info["name"].rstrip("/")
        return info


def _pack(tar, local, name, skipped):
    """The host's `local` into `tar` as `name`: a directory between two
    entries of its own (the last for its mtime), a symlink as a link, a
    hard link as a copy; a device, fifo or socket left out, in `skipped`."""
    meta = os.lstat(local)
    entry = _Entry(name)
    entry.mode, entry.mtime = meta.st_mode & 0o7777, max(int(meta.st_mtime), 0)
    if S_ISDIR(meta.st_mode):
        entry.type = tarfile.DIRTYPE
        tar.addfile(entry)
        for child in sorted(os.listdir(local)):
            _pack(tar, os.path.join(local, child), f"{name}/{child}", skipped)
        tar.addfile(entry)
    elif S_ISLNK(meta.st_mode):
        entry.type, entry.linkname = tarfile.SYMTYPE, os.readlink(local)
        tar.addfile(entry)
    elif S_ISREG(meta.st_mode):
        entry.size = meta.st_size
        with open(local, "rb") as f:
            tar.addfile(entry, f)
    else:
        skipped.append(local)


def _place(base, name):
    """Where a directory's tar's entry `name` goes, `base` standing for the
    directory: never outside it, by `..`, a root, or through a symlink."""
    if name.startswith("/") or ".." in name.split("/"):
        raise Error(f"{name}: not under {base}")
    target = base
    for part in name.split("/"):
        if target.is_symlink():
            raise Error(f"{name}: not under {base}")
        if part not in ("", "."):
            target = target / part
    if target.is_symlink():
        raise Error(f"{name}: not under {base}")
    return target


def _unpack(dumped, dest):
    """The tar `dump` wrote, as `dest`: a file's as the file, a directory's
    (its first entry `.`) into the directory; modes and mtimes kept."""
    dirs, skipped = [], []
    with tarfile.open(fileobj=dumped) as tar:
        is_dir_tar = None
        for entry in tar:
            if is_dir_tar is None:
                is_dir_tar = entry.isdir() and entry.name == "."
            target = _place(dest, entry.name if is_dir_tar else "")
            if entry.isdir():
                if not (target.is_dir() and not target.is_symlink()):
                    target.mkdir()
                dirs.append((target, entry.mode, entry.mtime))
            elif entry.isfile():
                with open(target, "wb") as f:
                    shutil.copyfileobj(tar.extractfile(entry), f)
                os.chmod(target, entry.mode)
                os.utime(target, (entry.mtime, entry.mtime))
            elif entry.issym():
                os.symlink(entry.linkname, target)
            elif entry.islnk():
                os.link(_place(dest, entry.linkname), target)
            else:
                skipped.append(entry.name)
    for target, mode, mtime in reversed(dirs):
        os.utime(target, (mtime, mtime))
        os.chmod(target, mode)
    if skipped:
        raise Error(f"skipped, not a file, directory or symlink: {', '.join(skipped)}")


class Snapshot:
    """A state held read-only in memory: it starts environments in its state."""

    def __init__(self, path):
        self._path, self._owner = path, os.getpid()

    @property
    def name(self):
        return self._path.stem

    def __repr__(self):
        return f"<picobox.Snapshot {self.name}>"

    def branch(self):
        return _branches(self._path, 1)[0]

    def branches(self, copies):
        return _branches(self._path, copies)

    def checkpoint(self, name):
        return _checkpoint(self._path, name)

    def stop(self):
        if self._owner == os.getpid():
            _stop(self._path)

    def __enter__(self):
        return self

    def __exit__(self, _kind, _value, _traceback):
        try:
            self.stop()
        except Ended:
            pass
        return False

    def __del__(self):
        try:
            self.stop()
        except BaseException:
            pass


# Servers started with `--end-with` end when the thread that spawned them
# does (PR_SET_PDEATHSIG follows the thread): one thread spawns them all,
# a new one in a forked process.
_spawner = None


def _spawn(argv):
    global _spawner
    if _spawner is None or _spawner[0] != os.getpid():
        asks = queue.Queue()

        def serve():
            while True:
                argv, answer = asks.get()
                try:
                    answer.put(subprocess.Popen(argv, stdin=subprocess.DEVNULL,
                                                stdout=subprocess.PIPE, stderr=subprocess.PIPE))
                except OSError as e:
                    answer.put(e)

        threading.Thread(target=serve, daemon=True).start()
        _spawner = (os.getpid(), asks)
    answer = queue.Queue()
    _spawner[1].put((argv, answer))
    spawned = answer.get()
    if isinstance(spawned, OSError):
        raise spawned
    return spawned


def run(image, args=(), *, memory=None, publish=True, journal=None, name=None,
        entrypoint=None, console=False, detach=False, timeout=None):
    if detach and timeout is not None:
        raise ValueError("timeout: not with detach")
    flags = [] if detach else ["--end-with", str(os.getpid())]
    if not publish:
        flags.append("--no-publish")
    options = {"-m": memory, "--journal": journal,
               "--name": name, "--entrypoint": entrypoint}
    for flag, value in options.items():
        if value is not None:
            flags += [flag, os.fspath(value) if flag == "--journal" else str(value)]
    if console:
        flags.append("--console")
    server = _spawn([_pbox(), "run", "-d", *flags, image, *args])
    # The name once the environment is up (the server's stdout then
    # /dev/null), or nothing.
    said, deadline = bytearray(), None if timeout is None else time.monotonic() + timeout
    fd = server.stdout.fileno()
    while True:
        left = None if deadline is None else max(deadline - time.monotonic(), 0)
        if not select.select([fd], [], [], left)[0]:
            why = f"pbox run passed {timeout} s{_threads(server.pid)}"
            server.kill()
            server.wait()
            raise Timeout(why)
        part = os.read(fd, 4096)
        if not part:
            break
        said += part
    server.stdout.close()
    name = said.decode().strip()
    if not name:
        why = server.stderr.read().decode(errors="replace").strip()
        server.wait()
        raise Error(why)
    if detach:
        server.wait()
        return Env.open(name)
    return Env(_socket(name, "sock"), server, os.getpid())


def _kept(args):
    made = subprocess.run([_pbox(), *args, "--end-with", str(os.getpid())],
                          stdin=subprocess.DEVNULL, capture_output=True)
    if made.returncode != 0:
        raise Error(made.stderr.decode(errors="replace").strip())
    return Snapshot(_socket(made.stdout.decode().strip(), "snap"))


def restore(path):
    return _kept(["restore", os.fspath(path)])


def replay(journal, at):
    return _kept(["replay", os.fspath(journal), "--at", str(at)])


def _listed(record):
    """The record at `record`, if its server is there."""
    try:
        listing = json.loads(record.read_text())
        stat = Path(f"/proc/{listing['pid']}/stat").read_text()
        status = Path(f"/proc/{listing['pid']}/status").read_text()
    except (OSError, ValueError):
        return None
    if int(stat.rsplit(") ", 1)[1].split(" ")[19]) != listing["pid_start"]:
        return None
    rss = [line for line in status.splitlines() if line.startswith("VmRSS:")]
    if not rss:  # a zombie
        return None
    listing["memory"] = int(rss[0].split()[1]) << 10
    return listing


def ps():
    run_dir, all = _data() / "run", []
    for path in sorted(run_dir.iterdir()) if run_dir.exists() else []:
        if path.suffix in (".sock", ".snap", ".json"):
            listing = _listed(path.with_suffix(".json"))
            if listing is None:
                path.unlink(missing_ok=True)
            elif path.suffix == ".json":
                all.append(listing)
    return all


def _qualified(reference):
    """`reference` as the store's names spell it (picobox-runtime's
    oci/reference.rs, without its checks)."""
    name, _, digest = reference.partition("@")
    base, colon, tag = name.rpartition(":")
    if not colon or "/" in tag:
        base, tag = name, "latest"
    host, slash, rest = base.partition("/")
    if slash and ("." in host or ":" in host or host == "localhost"):
        registry, repository = host, rest
    else:
        registry, repository = "docker.io", base if "/" in base else f"library/{base}"
    return f"{registry}/{repository}" + (f"@{digest}" if digest else f":{tag}")


def digest(image):
    name = _qualified(image) + " "
    try:
        lines = (_data() / "oci/names").read_text().splitlines()
    except FileNotFoundError:
        return None
    hexes = [line[len(name):] for line in lines if line.startswith(name)]
    return f"sha256:{hexes[0]}" if hexes else None


def gc(image):
    """`pbox gc <image>`: the bytes removed, as its lines say them (in
    tenths of a MiB)."""
    done = subprocess.run([_pbox(), "gc", image], capture_output=True)
    if done.returncode != 0:
        raise Error(done.stderr.decode(errors="replace").strip())
    lines = done.stdout.decode().splitlines()[:-1]
    return sum(round(float(line.split()[0]) * (1 << 20)) for line in lines)


def _version():
    said = subprocess.run([_pbox(), "--version"], capture_output=True, text=True).stdout
    commit = said.split()[-1] if said else "unknown"
    hex, dirty = commit.removesuffix("-dirty"), ".dirty" if commit.endswith("-dirty") else ""
    return f"0.1.1+g{hex[:7]}{dirty}"


__version__ = _version()
