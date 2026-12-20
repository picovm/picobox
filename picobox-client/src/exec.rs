use picobox_abi::control;
use std::io;

/// A command as our init's EXEC carries it (picobox-abi's `control`), an
/// image's or one in an environment (`Env::exec`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exec {
    /// Its directory (empty: the environment's).
    pub cwd: String,
    /// Who it runs as, as docker's `--user` names one (empty: an image's
    /// root, an environment's entrypoint's user).
    pub user: String,
    pub argv: Vec<String>,
    /// Its variables, `K=V`s (in an environment, added to the environment's).
    pub env: Vec<String>,
}

impl Exec {
    // An embedded NUL would shift every following field in init's EXEC.
    pub fn validate(&self) -> io::Result<()> {
        let Exec { cwd, user, argv, env } = self;
        let mut strings = [cwd, user].into_iter().chain(argv).chain(env);
        if strings.any(|s| s.contains('\0')) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(())
    }

    /// Its EXEC: `flags` (an entrypoint's `BACKGROUND`, a command's
    /// `TERMINAL` and `COUNTED`, or 0), then the command. A client's ask
    /// on the API socket too, which the server puts through to init,
    /// `COUNTED` taken off, as it does the STDIN messages after it (at most
    /// `MOST_STDIN` bytes each, an empty one last).
    pub fn message(&self, flags: u8) -> Vec<u8> {
        let Exec { cwd, user, argv, env } = self;
        control::Command::message(flags, cwd, user, argv, env)
    }
}
