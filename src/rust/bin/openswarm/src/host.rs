//! `run --on TARGET`, `sweep --on TARGET`, `ps`, `logs`, `stop`, `down` and `key set` (WORLD_UX
//! slices 4 and 5).
//!
//! The host workflow (DEPLOY.md: setup, run, export with receipts, the target plugins and their
//! trust boundary) is the `src/host` tool this binary carries (`support`): written once under the
//! user's cache and run with the system's `python3`. These verbs hand the process over to it
//! (`exec`, so a Ctrl-C reaches it directly and it tears the run down); the user names only
//! `openswarm`, and no checkout is needed. The kit is built on the run host from the git bundle of
//! this binary's commit, which the binary also carries. `key set` stays here: it reads the key from
//! stdin and writes it at mode 0600, and the key never appears on a command line.

use std::{
    ffi::OsString,
    io::{IsTerminal, Read, Write},
    path::PathBuf,
};

use anyhow::{bail, Context, Result};

/// The Python the host workflow runs on: `OPENSWARM_HOST_PYTHON`, else the first of `python3.13`,
/// `python3.12`, `python3.11` and `python3` on `PATH` that is 3.11 or newer (a stock macOS
/// `python3` is 3.9, and the workflow needs 3.11: `openswarm run --on` must not fail on that).
fn python() -> Result<OsString> {
    let new_enough = |p: &std::ffi::OsStr| {
        std::process::Command::new(p)
            .args(["-I", "-c", "import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if let Some(p) = std::env::var_os("OPENSWARM_HOST_PYTHON") {
        if new_enough(&p) {
            return Ok(p);
        }
        bail!("OPENSWARM_HOST_PYTHON={} is not Python 3.11 or newer", p.to_string_lossy());
    }
    ["python3.13", "python3.12", "python3.11", "python3"]
        .into_iter()
        .map(OsString::from)
        .find(|p| new_enough(p))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "the host workflow needs Python 3.11 or newer and none is on PATH: install one (or set OPENSWARM_HOST_PYTHON)"
            )
        })
}

/// `python3 -I -B <carried>/src/host/openswarm-host VERB ARGS...`, with this binary and its source.
pub fn command(verb: &str, args: Vec<OsString>) -> Result<std::process::Command> {
    let tool = crate::support::root()?.join("src/host/openswarm-host");
    let python = python()?;
    let mut cmd = std::process::Command::new(python);
    // isolated (-I) and no bytecode (-B): the carried tree stays exactly the binary's files
    cmd.arg("-I").arg("-B").arg(&tool).arg(verb).args(args);
    // the host tool resolves specs with this very binary (`plan --json`), never one found on PATH
    if let Ok(me) = std::env::current_exe() {
        cmd.env("OPENSWARM_BIN", me);
    }
    // the kit's source: the commit this binary was built from, as a git bundle it carries
    cmd.env("OPENSWARM_SOURCE_COMMIT", crate::support::COMMIT);
    cmd.env("OPENSWARM_SOURCE_DIRTY", crate::support::DIRTY);
    cmd.env("OPENSWARM_KIT_SOURCE", crate::support::KIT_SOURCE);
    match crate::support::source_bundle()? {
        Some(bundle) => cmd.env("OPENSWARM_SOURCE_BUNDLE", bundle),
        None => cmd.env_remove("OPENSWARM_SOURCE_BUNDLE"),
    };
    Ok(cmd)
}

/// Replace this process with the host workflow's `VERB ARGS...`.
pub fn exec(verb: &str, args: Vec<OsString>) -> Result<i32> {
    let mut cmd = command(verb, args)?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = cmd.exec();
        bail!("could not start the host workflow (python3): {error}")
    }
    #[cfg(not(unix))]
    {
        Ok(cmd.status()?.code().unwrap_or(1))
    }
}

/// `$OPENSWARM_CONFIG_DIR`, else `~/.config/openswarm`.
pub fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("OPENSWARM_CONFIG_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").context("HOME is not set; set OPENSWARM_CONFIG_DIR")?;
    Ok(PathBuf::from(home).join(".config/openswarm"))
}

/// `openswarm key set PROVIDER`: the key from stdin (not echoed on a terminal) to
/// `<config>/keys/PROVIDER.key`, mode 0600 in a 0700 directory. `run --on` hands its path to the
/// host workflow, which seals it on the run host; it never reaches a plugin, a guest or a log.
pub fn key_set(provider: &str) -> Result<i32> {
    if !provider.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') ||
        provider.is_empty() ||
        provider.len() > 32
    {
        bail!("provider {provider:?}: a gateway mode name such as `openai`");
    }
    let tty = std::io::stdin().is_terminal();
    if tty {
        eprint!("{provider} key (input hidden): ");
        let _ = std::io::stderr().flush();
        let _ = std::process::Command::new("stty").arg("-echo").status();
    }
    let mut raw = Vec::new();
    let read = if tty {
        let mut line = String::new();
        let r = std::io::stdin().read_line(&mut line).map(|_| raw = line.into_bytes());
        let _ = std::process::Command::new("stty").arg("echo").status();
        eprintln!();
        r
    } else {
        std::io::stdin().take(16 * 1024).read_to_end(&mut raw).map(|_| ())
    };
    read.context("reading the key from stdin")?;
    let key = String::from_utf8(raw).context("the key is not text")?;
    let key = key.trim();
    if key.is_empty() ||
        key.len() > 4096 ||
        key.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        bail!("expected one key on stdin (no spaces, at most 4096 bytes): openswarm key set {provider} < keyfile");
    }
    let dir = config_dir()?.join("keys");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{provider}.key"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let tmp = dir.join(format!(".{provider}.key.tmp"));
        let _ = std::fs::remove_file(&tmp);
        let mut f =
            std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(key.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)?;
    }
    #[cfg(not(unix))]
    std::fs::write(&path, key)?;
    println!(
        "{provider} key stored: {} (0600, {} bytes). `openswarm run --on TARGET` seals it on the run host; \
         it never goes to a target plugin.",
        path.display(),
        key.len()
    );
    Ok(0)
}

/// A `view --allow-host` value the viewer's Host guard cannot accept.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum AllowHostError {
    #[error("empty; expected NAME, NAME:PORT, [IPV6] or [IPV6]:PORT")]
    Empty,
    #[error("{0:?} is not a host name, an IPv4 address or a bracketed IPv6 address")]
    Name(String),
    #[error("{0:?} is not a port from 1 to 65535")]
    Port(String),
}

/// Checks one `view --allow-host` value before it reaches the viewer's command line: a host name
/// (letters, digits and inner hyphens per label, one trailing dot allowed) or IPv4 literal, or a
/// bracketed IPv6 literal, then an optional `:PORT` from 1 to 65535. Whitespace, slashes, a
/// leading `-` and a bare IPv6 address are refused, so the value can never read as another flag.
/// A bracketed IPv6 address is returned in its compressed form, the one a browser's Host header
/// uses.
pub fn allow_host(value: &str) -> Result<String, AllowHostError> {
    if value.is_empty() {
        return Err(AllowHostError::Empty);
    }
    let mut canonical = None;
    let (name, port) = if let Some(rest) = value.strip_prefix('[') {
        let (addr, tail) =
            rest.split_once(']').ok_or_else(|| AllowHostError::Name(value.into()))?;
        // Browsers send the compressed form (`[::1]`), so `[0:0::1]` is passed on as that.
        let addr =
            addr.parse::<std::net::Ipv6Addr>().map_err(|_| AllowHostError::Name(value.into()))?;
        canonical = Some(format!("[{addr}]{tail}"));
        match tail {
            "" => (None, None),
            _ => match tail.strip_prefix(':') {
                Some(port) => (None, Some(port)),
                None => return Err(AllowHostError::Name(value.into())),
            },
        }
    } else {
        match value.split_once(':') {
            Some((name, port)) => (Some(name), Some(port)),
            None => (Some(value), None),
        }
    };
    if let Some(name) = name {
        let labels = name.strip_suffix('.').unwrap_or(name);
        let label_ok = |l: &str| {
            !l.is_empty() &&
                l.len() <= 63 &&
                !l.starts_with('-') &&
                !l.ends_with('-') &&
                l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        if labels.is_empty() || labels.len() > 253 || !labels.split('.').all(label_ok) {
            return Err(AllowHostError::Name(name.into()));
        }
    }
    if let Some(port) = port {
        let ok = !port.is_empty() &&
            port.len() <= 5 &&
            port.bytes().all(|b| b.is_ascii_digit()) &&
            port.parse::<u32>().is_ok_and(|p| (1..=65535).contains(&p));
        if !ok {
            return Err(AllowHostError::Port(port.into()));
        }
    }
    Ok(canonical.unwrap_or_else(|| value.to_owned()))
}

/// The host workflow's `deploy-view` arguments for `openswarm view`: the port, each checked
/// `--allow-host` value (the workflow passes them to the viewer's `serve --allow-host`), then the
/// run.
pub fn view_args(run: Option<String>, port: u16, allow_hosts: &[String]) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["--port".into(), port.to_string().into()];
    for host in allow_hosts {
        args.push(format!("--allow-host={host}").into());
    }
    if let Some(run) = run {
        args.push(run.into());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::{allow_host, view_args, AllowHostError};

    #[test]
    fn allow_host_takes_names_addresses_and_ports() {
        for ok in [
            "localhost",
            "localhost:9999",
            "viewer.example.org",
            "viewer.example.org.:443",
            "10.0.0.7",
            "10.0.0.7:8788",
            "[::1]",
            "[::1]:9000",
            "host-1:65535",
        ] {
            assert_eq!(allow_host(ok).as_deref(), Ok(ok), "{ok}");
        }
        assert_eq!(allow_host("[0:0::1]:9000").as_deref(), Ok("[::1]:9000"));
        assert_eq!(allow_host("[0:0:0:0:0:0:0:1]").as_deref(), Ok("[::1]"));
    }

    #[test]
    fn allow_host_refuses_what_could_be_a_flag_a_path_or_a_bad_port() {
        let name = |s: &str| Err(AllowHostError::Name(s.into()));
        let port = |s: &str| Err(AllowHostError::Port(s.into()));
        assert_eq!(allow_host(""), Err(AllowHostError::Empty));
        assert_eq!(allow_host("-x"), name("-x"));
        assert_eq!(allow_host("--port"), name("--port"));
        assert_eq!(allow_host("evil host"), name("evil host"));
        assert_eq!(allow_host("a/b"), name("a/b"));
        assert_eq!(allow_host("a..b"), name("a..b"));
        assert_eq!(allow_host("a_b"), name("a_b"));
        assert_eq!(allow_host(":9000"), name(""));
        assert_eq!(allow_host("::1"), name(""));
        assert_eq!(allow_host("[::1"), name("[::1"));
        assert_eq!(allow_host("[nope]:80"), name("[nope]:80"));
        assert_eq!(allow_host("[::1]x"), name("[::1]x"));
        assert_eq!(allow_host("localhost:0"), port("0"));
        assert_eq!(allow_host("localhost:65536"), port("65536"));
        assert_eq!(allow_host("localhost:"), port(""));
        assert_eq!(allow_host("localhost:+80"), port("+80"));
        assert_eq!(allow_host("localhost:9999 "), port("9999 "));
    }

    #[test]
    fn view_args_pass_each_allow_host_through_before_the_run() {
        let hosts = vec!["localhost:9999".to_owned(), "[::1]:9000".to_owned()];
        let args = view_args(Some("r1".into()), 8795, &hosts);
        let args: Vec<_> = args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            ["--port", "8795", "--allow-host=localhost:9999", "--allow-host=[::1]:9000", "r1"]
        );
        assert_eq!(view_args(None, 8788, &[]), ["--port", "8788"]);
    }
}
