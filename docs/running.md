# Running: `pbox run`, the Python client, files, images, and GUIs

`pbox run` runs an image in the foreground. For a series of commands, start an idle environment with `pbox create` and use `pbox exec`. This document covers CLI usage, the Python client, file transfers, image builds, and GUI access. For how live environments and branching work internally, see [environments.md](environments.md).

### Binaries

`cargo install --path picobox --target x86_64-unknown-linux-musl` installs the `picobox` crate's two binaries side by side, statically linked as released (its `src/bin/`; without `--target`, they link glibc dynamically):

- **`pbox`** runs, drives, and inspects environments and serves every VM.
- **`pbox-oci`** handles image commands (`pull`, `import`, `build`, `local`, and `gc`). `pbox` execs it on demand, keeping TLS, HTTP, archive, and build code out of the VM-serving binary; `pbox-oci` in turn spawns the `pbox` beside it for a build's `RUN`s and `COPY`s, so it boots no VM itself.

Built for musl, neither binary loads a shared library, so they run on any x86-64 Linux host; both are linked non-PIE (`.cargo/config.toml`), so a start applies no relocations, and their addresses are not randomized. `pbox-oci` looks up a registry's name with musl's resolver, which reads `/etc/hosts` and the nameservers in `/etc/resolv.conf` (systemd-resolved's stub among them), not the host's NSS modules.

A build from the repository compiles the guest kernel and init with a pinned nightly (Cargo's artifact dependencies). `.github/package.sh` stages the crates a registry takes (`picobox-abi`, `picobox-client`, `picobox-vmm`, `picobox-runtime`, `picobox-oci`, `picobox`) with `picobox-runtime`'s package carrying the kernel, init and the commit already built, in `prebuilt/`, which its `build.rs` reads in their place. A build from those packages needs stable Rust alone and no git, and links dynamically without `--target` (the panic setting, abort, is carried in `picobox`'s own manifest); the script checks that it embeds the same kernel, init and commit, and that `cargo install picobox` installs both commands.

From the repository root, `cargo build-pbox` builds the same static commands as the release in `target/x86_64-unknown-linux-musl/release/`. This leaves the Rust SDK and Python extension on the host target.

For a checkout with prepared local images, `cargo build --release --target x86_64-unknown-linux-musl -p picobox --no-default-features --features cli --bin pbox` skips the OCI build. Pulling an image or regenerating its files after an init or format change requires the matching `pbox-oci`. Keep both default features (`cli` and `oci`) for a full installation.

## Running an image

`pbox run` starts an OCI image using its stored configuration (entrypoint, command, environment, and working directory; see [images.md](images.md)).

- By default the image runs its `ENTRYPOINT` followed by its `CMD`. Arguments after the image replace `CMD` and keep `ENTRYPOINT`. An explicit `--entrypoint` clears `CMD`. Use `--entrypoint ''` to supply the entire command yourself.
- TCP listeners are published on the host at `127.0.0.1` on the same ports when available. Use `--no-publish` to keep them guest-only. [Network details](network.md#host-published-listeners).
- `-m <size>` sets guest RAM (default `2g`, e.g., `512m` or `8g`). Image files are mapped read-only and do not count against this limit; files written during the run do.
- `-e K=V` adds or overrides environment variables (init also sets Docker's defaults; see [environments.md](environments.md#init)).
- The configured working directory is passed via the boot block and created if missing.

VM teardown takes a few milliseconds, so `pbox run` exits as soon as the guest finishes and hands VM cleanup to a child process. This lets harnesses reading stdout/stderr proceed without waiting for teardown. A `pbox create` environment's server does the same once it has answered a stop.

To remove images from the store, run `pbox gc <image>`. This forgets the image name and sweeps any unreferenced files (including older format versions; see [images.md](images.md)).

Run `pbox --help` for the full command list, and `pbox --version` for the build commit (with `-dirty` if built with uncommitted changes).

## Commands in an environment (`pbox exec`)

`pbox create IMAGE` prints the name of a new idle environment. It starts
only init, skipping both `ENTRYPOINT` and `CMD`. The image's working
directory, user and environment variables still apply.

`pbox exec <name> <command>...` executes the supplied command directly. Stdout and stderr are streamed separately, and `pbox exec` exits with the command's exit code.

For many short commands, keep an `Env` in Python or Rust. Each `exec` connects directly to the VM socket and returns its own exit status and journal index. Each CLI call also starts a host process. The [static release binaries](#binaries) avoid loading shared libraries on every call.

For a fixed sequence that needs only one result, use a single guest shell, e.g. `pbox exec "$name" sh -c 'pwd && git status --short'`. The shell stops at the first failure and the CLI reports one exit status and one `--index` value for the sequence.

`pbox create` refuses `--stat` and `--trace`: count one command with `pbox exec --stat`, or record a journal and replay it with either flag.

Supported flags mirror `docker exec`:

- `-w <dir>`: working directory for the command.
- `-e K=V`: sets an environment variable over the environment's (sent in init's EXEC message).
- `-u <user>` (`--user`): runs as `<user>` (`name` or `uid`, optionally `:group` or `:gid`), resolved via the image's `/etc/passwd`. An unknown user exits with code `1` and Docker's error message.
- `-i`: forwards `pbox exec`'s stdin to the command (otherwise stdin is empty).
- `-t`: allocates a 24x80 pseudo-terminal with `TERM=xterm` unless already set in the environment or via `-e` (the host's `TERM` is never forwarded). With `-it`, the local TTY is placed in raw mode so keystrokes (including `^C`) go straight to the guest, and restored on exit, error, panic, `SIGTERM`, or `SIGHUP` (`SIGKILL` leaves it raw). Passing `-it` without a TTY fails with `"the input device is not a TTY"` (exit `1`). Keystrokes are journaled like any other input, so interactive sessions replay.
- `--index <file>`: writes the post-command journal index (decimal + newline) to `<file>` without altering stdout or stderr. `pbox load <journal> --at <index>` restores the environment to that exact point.
- `--stat[=json]`: prints guest instruction and branch counts for the command (see below).

Commands that fail to start return Docker's standard exit codes ([environments.md](environments.md#init)). If the environment's server exits mid-command, `pbox exec` fails with `"the command ended unfinished"`.

## Branches and snapshots

Use `pbox branch` for one runnable copy. For repeated attempts, keep a
frozen snapshot and branch it as many times as needed.

| Source | Frozen snapshot | Runnable environment |
| --- | --- | --- |
| Live environment | `pbox snapshot <env>` | `pbox branch <env>` |
| In-memory snapshot | Already frozen | `pbox branch <snapshot>` |
| Saved file | `pbox load <file>` | `pbox branch <file>` |
| Recorded step | `pbox load <journal> --at 42` | `pbox branch <journal> --at 42` |

Each command prints a server name. If a server and file share a name,
use `./file` to select the file for `branch`.

Start with `pbox create --journal task.pbox <image>` to enable saving.
`pbox save <env-or-snapshot> ready` writes `task.pbox.checkpoints/ready`
and prints the path. Use a fresh name each time.
Keep the journal and its checkpoints directory together. Use `pbox replay <journal>` to
reproduce the recorded run offline through completion.

## Run statistics (`--stat`)

`pbox run --stat` and `pbox replay --stat` print host-observed metrics to stderr after the run finishes (in `perf stat` style under a `pbox stat:` header). `--stat=json` prints the same fields as a single JSON object. Nothing is read from guest memory (`picobox-runtime/src/counts.rs`).

| Field | Description |
|---|---|
| `instructions` | Retired guest instructions (`instructions:G`) measured on the vCPU thread. Prints `unavailable` (JSON `null`) if perf counters cannot be opened (e.g., `kernel.perf_event_paranoid > 1` or no PMU), or `multiplexed` (JSON `null`) if counters were multiplexed by the host kernel. |
| `wall_us` | Total wall-clock microseconds from command start (before reading the image) to printing stats (after journal flush). |
| `started_unix_us` | Host Unix timestamp (µs) at command start. |
| `vm_us` | Microseconds from start to VM launch (image load, KVM setup, journal open), before opening perf counters. |
| `first_output_us` | Microseconds from start to the guest's first write to stdout (omitted if no stdout was written). |
| `branches` | Retired guest branch instructions (`branches:G`), read in the same perf group as `instructions` (`unavailable` or `multiplexed` under the same conditions). |

Guest virtual time is not included because the host does not track it. Replays reproduce `instructions` to within ~1 ppm (a host interrupt during a `rep` string instruction can double-count it); replaying a branch's journal includes its parent prefix from boot.

`pbox exec --stat[=json]` prints `instructions` and `branches` for the duration of one command. Counters are opened on the vCPU thread only when requested, and the `COUNTED` flag is stripped before reaching the guest so counted and uncounted commands produce identical journals. Counts cover everything the guest runs between command dispatch and exit (including init and any background processes).

## Syscall tracing (`--trace`)

`pbox run --trace` and `pbox replay --trace` print one line per syscall to stderr (`picobox-runtime/src/trace.rs`). The VMM intercepts syscall entry and return from outside the guest, so tracing does not change guest execution or memory layout—a journal recorded without `--trace` replays identically with it.

Each line has the format:

```text
<index> <time> <thread> <name> <arg0> <arg1> <arg2> = <result> ins <n>
```

- **`index`**: journal event count before syscall entry. A syscall that reads from the host receives the journal response at this index (inspect with `pbox journal`, or stop just before it with `pbox load <journal> --at <index>`).
- **`time`**: guest virtual time in nanoseconds ([time.md](time.md)).
- **`thread`**: kernel thread slot (`tid - 1` until a slot is reused).
- **`name`**: x86-64 syscall name (or numeric ID if unknown).
- **`arg0` `arg1` `arg2`**: first three arguments in hex.
- **`result`**: return value in hex, negative decimal errno, or `wait` if the syscall blocked (each retry prints its own line).
- **`ins`**: guest instructions executed between syscall entry and this line (or thread switch).

Syscalls that never return (such as `exit_group`) emit no line, and blocking syscalls are printed when the scheduler switches away.

## Python (`picobox-py`)

For one command use `picobox.run`. For repeated commands, file transfers
or branches, use `with picobox.create(image) as env:` and call `env.exec`.

### Module functions

- `picobox.run(image, args=(), *, stdin=None, memory=None, journal=None, publish=True, entrypoint=None, timeout=None) -> Result` runs the foreground `pbox run` command. It uses the image defaults unless overridden. Pass arguments as a sequence and stdin as bytes. The result has `exit_code`, `stdout` and `stderr`, including CLI diagnostics on startup failure. `index` and `instructions` are `None`. A timeout covers the entire run and raises `picobox.Timeout` with partial output.
- `picobox.create(image, *, memory=None, publish=True, journal=None, name=None, console=False, timeout=None) -> Env` starts an idle environment without running `ENTRYPOINT` or `CMD`. The timeout covers startup only.
- `picobox.branch(path, *, at=None) -> Env` starts a live branch directly from a checkpoint, or from a journal when given an index with `at`.
- `picobox.load(path, *, at=None) -> Snapshot` retains a checkpoint (omit `at`) or a journal position (pass `at=index`) for repeated branches. Use `branch` for a single runnable copy.
- `picobox.__version__` is the Python package version. Use `pbox --version` for the launcher commit.

`run` and `create` accept `memory` in bytes or as a size string like `"8g"`. By default `run` publishes listeners on `127.0.0.1` and `create` gives the environment its own loopback address. Pass `publish=False` for `--no-publish`. If the command (`run`) or startup (`create`) exceeds `timeout` seconds, Picobox kills the spawned `pbox` process and raises `picobox.Timeout`.

### `Env` and `Snapshot`

- `.save(name) -> path` on either handle saves a snapshot under `<journal>.checkpoints/`. Pass a new name such as `"ready"`, then use the returned path with `picobox.load` or `picobox.branch`. Start the original environment with `journal=` to enable saving.
- `.name`: its name, which `pbox exec`, `pbox stop` and the other CLI commands take. Use `pbox create` for an environment that outlives Python.
- `Env.exec(argv, *, cwd=None, env=None, stdin=None, timeout=None, user=None, stat=False) -> Result`: executes a command (`user` a string, as docker's `--user`: a name, a uid, or `uid:gid`) and returns a `Result` with `stdout` (`bytes`), `stderr` (`bytes`), `exit_code` (`int`, low byte), `index` (`int`, journal index for `--at`), and `instructions` (`int | None`, populated when `stat=True` and counters are available and not multiplexed). Passing `env` sets those variables over the environment's (sent in init's EXEC message); guest `execve` enforces a 128 KiB per-argument limit (`E2BIG`, exit `126`).
- `Env.branch() -> Env` and `Env.branches(n) -> list[Env]`: creates one or `n` copy-on-write branches (in a single pause for `branches`). Any listener port that cannot be bound on the host stays guest-only, its record's `unreachable` saying why ([environments.md](environments.md)).
- `Env.snapshot() -> Snapshot`, `Env.stop()`: lifecycle operations. `Env` also supports `with ... as env:` to stop on exit. A handle reaches only the environment it was made for: once that has ended, its requests raise `Ended`, and stopping or dropping the handle leaves any new environment with the same name running.
- `Env.upload(local, path) -> int`, `Env.download(path, local) -> int`, `Env.write(path, data) -> int`, `Env.read(path) -> bytes`: file transfers (see below); `upload`, `download` and `write` return the journal index after them, for `branch` or `load` with `at=`.
- `Result`, `Env` and `Snapshot` have a `repr` (a `Result`'s shows its first 60 bytes of `stdout` and `stderr`).
- `Snapshot`: provides `.branch() -> Env`, `.branches(n) -> list[Env]`, `.stop()`, and `.name`. `Snapshot` also supports `with ... as at:` to stop on exit.

### Timeouts and errors

- `picobox.Error` (subclass of `RuntimeError`): raised when `run` cannot collect an exit status because Python ignores `SIGCHLD`, for failed environment starts, a checkpoint name already taken, a stop the server didn't take, and file transfer errors without an errno (a FIFO not uploaded, a file upload to a path ending in `/`).
- `picobox.Ended` (subclass of `picobox.Error`): the environment or snapshot is not there (`"no such environment"`: stopped, past a timeout, ended on its own, or never started) or ended mid-command (`"the command ended unfinished"`). A lost connection during another operation can also raise `Ended`. Catch `picobox.Error` to include server-reported failures.
- `picobox.Timeout` (subclass of `picobox.Error`): raised when `run`, startup or `exec` exceeds `timeout` seconds. An `exec` timeout stops the whole environment, not just the command: a command spinning without syscalls never returns to the guest kernel, so only stopping the VM ends it. For a command that may hang, snapshot or branch first and run it in the branch (`with env.branch() as b: b.exec(argv, timeout=60)`), so a timeout loses only the branch. Environment timeouts include thread diagnostics (state, kernel wait channel, and CPU ticks from `/proc`) for the serving `pbox` process when started by this Python process.
- `OSError`: raised when Python cannot spawn `pbox` for `run`, or with the errno for the file calls' errors in the guest (`env.read` of a missing file raises `FileNotFoundError`, an upload into a path under a file `NotADirectoryError`), a host file `upload` can't read, and other socket errors; `download`'s host-side errors are `picobox.Error`.
- A signal's exception (Ctrl-C's `KeyboardInterrupt`) interrupts a waiting `exec`: it hangs up, which kills the command (unless it spins without syscalls) but leaves the environment running, and raises it with `.stdout` and `.stderr` as far as they came. Python runs signal handlers on its main thread only, so an `exec` on another thread (`asyncio.to_thread`) is ended by stopping its environment instead.
- Any `picobox.Error` (including `Timeout`) raised by `exec` carries `.stdout` and `.stderr` (`bytes`) with all output produced up to the failure.

### Lifecycle and installation

`run` uses the host command line, including its argument size limits. Use
`stdin` for large input. A foreground process can outlive Python if Python
is killed before it can clean up.

The Python binding uses the Rust client for live environments and snapshots. Starting an environment spawns `pbox` (located beside the module, or on `PATH`) rather than forking Python, avoiding deadlocks in multithreaded processes. Starts (including branches and snapshots from files) watch the Python process through a pidfd. Branches can outlive their source. Owner exit wakes servers waiting for requests or command input. A blocked startup or a guest that never returns to the control channel can outlive the owner. See [server lifecycle](environments.md#server-lifecycle-and-ownership). A handle from `create`, `branch`, `branches` or `snapshot` also stops its environment or snapshot once Python drops it, in the process that made it only. In a process forked from the maker (`os.fork`), such a handle's `stop` and `with` do nothing either, so a child can't end its parent's environments.

A forked child can run commands on an inherited handle. Passing `timeout`
to its `exec` raises `ValueError` before submission because a timeout
stops the whole environment. Use `env.branch()` in the child for a copy
that the child can stop. The branch still watches the original owner.

The server watches the Python process whichever thread started it
and whether or not the main thread has returned. A signal handler's
exception during a start, a branch or a snapshot leaves no server running.
How the client does both is in
[environments.md](environments.md#client-api-and-command-execution). A
blocking socket wait releases the GIL.

Install with `pip install picovm`: a release's wheel carries `pbox` and
`pbox-oci` beside the module. From a clone, `pip install ./picobox-py`
builds the Python package and its extension using maturin. Put the matching
`pbox` and `pbox-oci` on PATH when installing from source.

## Files in and out (`pbox cp` and transfer APIs)

Init handles file transfers directly, so transfers work without host mounts or an image's `sh`, `cat` or `tar`. For plain reads and writes, the stream begins with an eight-byte length. Copies in either direction use a 28-byte header with size, mtime, mode, uid and gid. A regular file carries raw bytes, a directory a stream of entries. Each entry has a kind, path length and file header, then the path and any file bytes or link target. An end record completes the directory. The declared size lets the receiver detect truncated files. A file-only `get` rejects directories before walking them. Dockerfile `COPY` alone can pass a source basename to `put` for use inside a directory.

**Name the final path in both directions.** Copying a file to a directory or a directory to a file fails. A directory merges into the destination, keeping unrelated entries. Uploads and downloads create missing parent directories. For example, `env.upload("main.py", "/work/main.py")` writes that file even if `/work` is new.

For ordinary uploads, the client lists the source tree and streams the contents one file at a time. Keep the source stable until the transfer finishes. A read error can leave a partial copy. Build `COPY` retains the bytes it hashes so a change during cache lookup cannot alter the uploaded contents.

Transfers use the `exec` protocol. They wait for the current command to finish and leave the VM running. Uploads and writes travel over stdin and enter the journal. All file data sent by init and all transfer diagnostics return over CONTROL, so background logs cannot mix with them. The journal records the GET request and omits the file contents and diagnostics. An interrupted download can leave a partial local file. Reads, downloads and uploads run as root. Writes use the environment's default guest user.

An interrupted write can leave a partial file. Writes and uploads open
destinations in nonblocking mode so a full named pipe cannot stall the
environment. A write to a slow pipe can fail with `EAGAIN` after some
bytes have been written.

- **`Env::upload(local, path)`**: copies a host file to `path`, or a host directory's contents into `path` (creating missing parent directories). The guest's kernel resolves `path`, following its symlinks on the way. Preserves modes and mtimes; symlinks inside a directory are copied as links; host hard links are uploaded as copies; an existing file at the target is replaced, a symlink there is written through (its target made if missing, as Docker's `COPY` does), and existing directories retain their other contents.
- **`Env::download(path, local)`**: copies a guest file to `local`, or a guest directory's contents into `local` (creating `local` if missing). A symlink at `path` itself is followed (`docker cp` copies the link unless given `-L`); those under it stay links. Preserves modes, mtimes, symlinks, and hard links, and rejects path traversal (`..` or writes through symlinks created during extraction) outside `local`. Rust and Python return the journal index at completion.
- **`Env::write(path, data)`**: streams raw bytes to exactly `path` like shell redirection (`O_WRONLY | O_NONBLOCK | O_CREAT | O_TRUNC`). The guest follows symlinks, updates the modification time on its clock and keeps the existing inode, hard links, owner and permissions. New files use mode `0666` subject to the guest umask. Missing parents give `ENOENT`. If the path resolves to a directory, the write fails with `EISDIR`. A guest socket reopened through `/proc/self/fd` fails with `ENXIO`.
- **`Env::read(path)`**: `download` into memory: a guest file's bytes, a symlink followed, as many as its size says (a `/proc` or `/sys` path is refused, as their files report size `0`: read one with the image's `cat`); a directory fails.
- **`pbox cp <name>:<path> <dest>`** copies to exactly `<dest>` using `download`.
- **`pbox cp <src> <name>:<path>`** copies to exactly `<path>` using `upload`.

Python `read` fills the result bytes directly up to 64 MiB. Larger reads collect the actual contents before allocating the Python object, since even a nearly empty sparse file can declare a huge size. Use `download` to stream large files to disk.

Devices, FIFOs, and sockets are skipped (uploads report an error naming any skipped special file after copying the rest; guest sockets are omitted from dumps). A guest file error carries its errno and path. Python exposes these as `OSError.errno` and `OSError.filename`. Reading a directory raises `IsADirectoryError`.

## Building an image (`pbox build`)

`pbox build` builds an OCI image directly in Picobox without Docker (`picobox-oci/src/dockerfile.rs`):

```bash
pbox build [-t <image>] [-f <Dockerfile>] [--build-arg K=V]... [--no-cache] [-m <size>] <context>
```

It prints the resulting image digest to stdout (`RUN` output goes to stderr) and tags it as `<image>` when `-t` is given. By default, it reads `Dockerfile` from `<context>`.

### Parsing

Each logical line is one instruction (backslash continuations joined, comments stripped). Words split on unquoted whitespace; `'...'` is literal, while `"..."` and bare words expand `$NAME` and `${NAME}` from `ARG` and `ENV` (with `ENV` taking precedence). `RUN` supports heredocs (`cat > f <<'EOF'`); `<<` inside quotes does not open a heredoc, and `<<-` (tab stripping) is rejected.

### Supported instructions

- **`FROM <image> [AS <name>]`**: starts a new build stage (numbered from `0`, each with its own image state, `ARG`s, and `WORKDIR`). Only `ARG` may appear before the first `FROM`; duplicate stage names are rejected. `<image>` may reference an earlier stage (case-insensitive; the new stage starts with that stage's `ARG`s and `WORKDIR`s), `scratch`, or an image from the store (pulled if missing). Images with `ONBUILD` triggers are rejected. Every stage is built in order, and the final stage becomes the output image.
- **`RUN <command>`**: supports shell form (`/bin/sh -c`) and exec form. Starts the current stage image in a VM with `-m` RAM (default `pbox run` RAM), current `WORKDIR` (created if missing), `USER`, `ARG`s, and `ENV`. The VM is an environment of the `pbox` beside `pbox-oci`, so `pbox-oci` itself boots no VM, and a build killed mid-`RUN` takes the environment with it; a lost cached layer is remade with the same launcher and a journal branch request. Guest RAM also holds written files, so large installs (such as `apt-get install`) may need a larger `-m` to avoid `ENOSPC`. After the command exits, only what it changed (from the kernel's `/proc/diff`: new, modified and renamed entries, and whiteouts for removed ones) is packaged into a new layer ([files.md](files.md), [images.md](images.md)). File timestamps come from the build clock, so two uncached builds differ in mtimes as in Docker.
- **`COPY <src>... <dest>`**: on a cache miss, starts the current stage image in a VM as `RUN` does, uploads each source there (`Env::upload`), and makes the layer from what changed, as a `RUN`'s. Multiple sources require a trailing `/` on `<dest>`; a file goes inside `<dest>` if it ends in `/` or `.`, is a `WORKDIR`, or is a directory of the image. Relative destinations are from `WORKDIR`, and the guest's kernel follows the image's symlinks on the way, so a `COPY` writes through them as Docker's does. Copied entries are owned by root with host modes and mtimes (whole seconds); symlinks inside copied directories remain symlinks; a device, FIFO or socket among the sources fails the step; sources must resolve inside `<context>`.
- **`COPY --from=<source> <src>... <dest>`**: copies from an earlier stage (by name or index) or an external image (pulled if missing), started in a second VM: each source is dumped there (`Env::copy_to`, the source's kernel following its symlinks) and loaded into the first. Sources are relative to the source image's root (not `WORKDIR`), and preserve owners, modes, mtimes, hard links, and symlinks under them; devices and FIFOs are left out. Paths containing `..` or touching init-layer paths (`/dev`, `/proc`, `/etc/hosts`, `/etc/resolv.conf`, the CPU lists in `/sys/devices/system/cpu`, `/pbox-init`, or parent directories containing them such as `/etc`, `/sys` or `/`) are rejected; the rest of `/sys` is the image's to copy.
- **`ENV K=V...`**, **`ARG K[=V]...`**, **`WORKDIR`**, **`USER`**, **`ENTRYPOINT`**: update image configuration following Docker semantics. Global `ARG`s before the first `FROM` are visible on `FROM` lines and enter a stage only when redeclared there; an `ARG` declared again with no default keeps its value unless a global gives one. `ENTRYPOINT` clears any inherited `CMD`.

### Step caching and build records

`pbox build` caches steps per `pbox` build under `builds/cache/<b>/` (keyed by kernel and init digests and the layer format, `CHANGESET`, so upgrading `pbox` invalidates old caches; bare `pbox gc` prunes caches from other builds):

- **`RUN` cache key**: current manifest digest (all prior layers + config), command, `ARG`s, and `ENV` (not `-m` RAM size or upstream network changes; use `--no-cache` to bypass). Each cache entry stores the layer digest/size and the step's journal. If a cached layer was later garbage-collected, `pbox build` replays the cached journal to regenerate the identical layer rather than re-running against the live network.
- **`COPY` cache key**: current manifest digest, the destination, and the sources' names, modes, and contents (ignoring mtimes).
- **`COPY --from` cache key**: current manifest digest, source image manifest digest, and source/destination paths.

Every step that runs a VM (`RUN`, `COPY`, `COPY --from`) is journaled and cached alike: the entry keeps the step's journal (a `COPY`'s holds the uploaded bytes, its exec's stdin), a hit starts no VM, and a layer lost to `pbox gc` is made again by replaying the journal.

While a build is in progress, each stage's intermediate image is temporarily tagged `localhost/pbox-build/<build>-<n>` to protect it from concurrent `pbox gc`, then untagged when the build ends. If a step fails, the build stops (a `RUN` with its exit code) and preserves its record under `builds/records/<build>/` so you can debug it with `pbox replay`. `pbox gc` preserves failed build records and the current build's step cache.

### Unsupported Dockerfile features

The following are rejected with an error message: `FROM` flags (`--platform`), `COPY` flags other than `--from` (`--chown`, `--chmod`, `--link`, `--parents`, `--exclude`), wildcards in `COPY` sources, `RUN` flags (`--mount`), standalone or non-`RUN` heredocs, parameter-expansion modifiers (`${NAME:-word}`), `.dockerignore`, `--target`, declaring a BuildKit platform `ARG` (`TARGETARCH`, etc.), and other instructions (`ADD`, `CMD`, `LABEL`, `HEALTHCHECK`, etc.).

## Seeing a GUI program

GUI applications run inside the guest using an X server and a VNC server in the image. Because each guest TCP listener is also bound on the host at the environment's loopback address ([network.md](network.md)), you can view it from a remote machine via SSH port forwarding.

For `pbox run selenium/standalone-chrome`, open [noVNC](http://127.0.0.1:7900/) on the host.

For a service started via `exec`, find the environment's address with `pbox ps` (for example, `127.0.81.1`), forward the VNC port, and connect your VNC client to `localhost:5900`:

```bash
ssh -L 5900:127.0.81.1:5900 <dev-machine>
```

Because any local user on the host can reach the environment's loopback listeners, protect the VNC server with a password injected from the host via `pbox exec -i` before starting the server—never generate a password inside the guest, as guest randomness is deterministic ([design.md](design.md#determinism-by-construction)). Injected input is stored in the journal, which only its owner can read ([journals.md](journals.md#durability-permissions-and-compatibility)).

To capture a screenshot from the guest (using `netpbm` in the image):

```bash
pbox exec <name> sh -c 'xwd -root -display :0 | xwdtopnm | pnmtopng > /tmp/shot.png'
pbox exec <name> cat /tmp/shot.png > shot.png
```
