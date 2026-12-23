//! Start a VM in this process or a detached child. The CLI and SDK
//! share this path after decoding their arguments or request.

use picobox::EnvConfig;
use picobox_client::LaunchRequest;
use picobox_client::registry::name_of;
use picobox_runtime::env::{self, Started};
use std::error::Error;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Instant;
use std::{io, process};

pub(super) enum Mode {
    Serve(Option<OwnedFd>),
    Foreground(env::Foreground),
}

pub(super) fn managed(data: &Path, pid: u32) -> Result<(), Box<dyn Error>> {
    let owner = env::pidfd(pid)?;
    // Check after opening the pidfd in case the starter was replaced.
    if std::os::unix::process::parent_id() != pid {
        return Err("its starter has ended".into());
    }
    serve(data, LaunchRequest::read_stdin()?, Some(owner))
}

pub(super) fn serve(
    data: &Path,
    request: LaunchRequest,
    owner: Option<OwnedFd>,
) -> Result<(), Box<dyn Error>> {
    match request {
        LaunchRequest::Create(env) => image(data, env, &[], Mode::Serve(owner)),
        LaunchRequest::Branch(saved) => start(owner, |owner| env::branch(data, saved, owner)),
        LaunchRequest::Load(saved) => start(owner, |owner| env::snapshot(data, saved, owner)),
    }
}

pub(super) fn image(
    data: &Path,
    mut env: EnvConfig,
    vars: &[(&str, &str)],
    mut mode: Mode,
) -> Result<(), Box<dyn Error>> {
    let started = Instant::now();
    let mut plan = |opts: &mut EnvConfig| {
        let foreground = match &mut mode {
            Mode::Foreground(f) => Some(f),
            Mode::Serve(_) => None,
        };
        env::plan(data, opts, foreground)
    };
    let (image, hex, mut run) = if let Some(local) = plan(&mut env)? {
        local
    } else {
        // Pull a missing image or rebuild its files with the current init.
        let status = oci()?.args(["local", &env.image]).status()?;
        if !status.success() {
            process::exit(status.code().unwrap_or(1));
        }
        plan(&mut env)?.ok_or("the image made local is gone")?
    };
    if run.exec.argv.is_empty() && matches!(mode, Mode::Foreground(_)) {
        eprintln!("pbox: the image has no command; give one");
        process::exit(2);
    }
    for &(name, value) in vars {
        picobox_runtime::set_var(&mut run.exec.env, name, value);
    }
    let header = picobox_runtime::journal::Header {
        image: hex,
        boot: run.boot_block()?,
        publish: !env.no_publish,
    };
    drop(run);
    match mode {
        Mode::Serve(owner) => start(owner, |owner| env::run(data, image, header, env, owner)),
        Mode::Foreground(foreground) => foreground.run(data, &image, header, env, started),
    }
}

/// `pbox-oci`, the binary beside this one (one build: running.md).
pub(super) fn oci() -> io::Result<process::Command> {
    Ok(process::Command::new(std::env::current_exe()?.with_file_name("pbox-oci")))
}

fn start<F: FnOnce()>(
    owner: Option<OwnedFd>,
    prepare: impl FnOnce(Option<OwnedFd>) -> Started<F>,
) -> Result<(), Box<dyn Error>> {
    // The SDK waits for this process itself. Only the short-lived CLI
    // forks, and exits as soon as its child has detached.
    let report = if owner.is_none() {
        let (reader, writer) = io::pipe()?;
        // Even if the shell ignored SIGCHLD, keep our child's pid until waitpid.
        // SAFETY: restore the default, no handler to run.
        if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: the launcher is single threaded.
        match unsafe { libc::fork() } {
            -1 => return Err(io::Error::last_os_error().into()),
            0 => Some(writer),
            child => {
                drop(writer);
                return Ok(announce(reader, child)?);
            }
        }
    } else {
        None
    };
    close_inherited()?;
    let (path, serve) = prepare(owner).map_err(|e| format!("the environment didn't start: {e}"))?;
    let_go(&path, report)?;
    serve();
    Ok(())
}

fn announce(mut reader: io::PipeReader, child: libc::pid_t) -> io::Result<()> {
    let mut name = String::new();
    if reader.read_to_string(&mut name)? == 0 {
        // The child reports startup errors on the original stderr.
        // SAFETY: no status written (a null pointer).
        unsafe { libc::waitpid(child, std::ptr::null_mut(), 0) };
        process::exit(1);
    }
    writeln!(io::stdout(), "{name}").inspect_err(|_| {
        // SAFETY: our unreaped child. No caller got its name.
        unsafe {
            libc::kill(child, libc::SIGKILL);
            libc::waitpid(child, std::ptr::null_mut(), 0);
        }
    })
}

/// A server lets go of its starter's terminal: a process group of its
/// own, so a Ctrl-C or a shell's SIGHUP doesn't reach it, and stdio
/// /dev/null (a harness reads its starter's output until it closes). Not a
/// session of its own (setsid): with autogroups on, a session gets its own
/// scheduler group per host CPU, and the servers would no longer share
/// their starter's session's CPU share.
fn let_go(socket: &Path, report: Option<io::PipeWriter>) -> io::Result<()> {
    let null = File::options().read(true).write(true).open("/dev/null")?;
    if report.is_none() {
        // The client and launcher can have different stores and working directories.
        let path = std::path::absolute(socket)?;
        let mut out = io::stdout().lock();
        out.write_all(path.as_os_str().as_bytes())?;
        out.flush()?;
    }
    // SAFETY: no memory involved; this process's own group.
    unsafe { libc::setpgid(0, 0) };
    for fd in 0..3 {
        // SAFETY: stdio's fds, which std's handles go on using: now
        // /dev/null, a file as good as the terminal they replace.
        if unsafe { libc::dup2(null.as_raw_fd(), fd) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    if let Some(mut report) = report {
        report.write_all(name_of(socket).as_bytes())?;
    }
    Ok(())
}

/// The fds our caller left open (a flock'd lock, say), which an
/// environment would otherwise hold for as long as it lives; Firecracker's
/// jailer closes them too. Inherited fds are the ones without
/// close-on-exec: every fd we open has it (std's, and KVM's own).
fn close_inherited() -> io::Result<()> {
    let fds = fs::read_dir("/proc/self/fd")?
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok());
    for fd in fds.filter(|&fd| fd > 2) {
        // SAFETY: a query on an fd number, open or not.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } == 0 {
            // SAFETY: inherited (no close-on-exec, which all of ours have),
            // so nothing of ours owns it.
            unsafe { libc::close(fd) };
        }
    }
    Ok(())
}
