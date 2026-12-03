//! Running a runtime's CLI (`container`, `docker`, `sw_vers`): a time limit, bounded output, no
//! shell.

use std::{process::Stdio, time::Duration};

use anyhow::{bail, Context, Result};
use tokio::{io::AsyncReadExt, process::Command};

/// The most of a CLI's stdout or stderr kept; the rest is drained unread.
const OUT_CAP: u64 = 1 << 20;

#[derive(Debug)]
pub struct Out {
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    /// `stderr` (or `stdout` when it is empty), trimmed and cut to one readable line for an error
    /// message.
    pub fn why(&self) -> String {
        let s = if self.stderr.trim().is_empty() { &self.stdout } else { &self.stderr };
        let s = s.trim().lines().last().unwrap_or("").trim();
        let s: String = s.chars().take(300).collect();
        if s.is_empty() {
            format!("exit {:?}", self.code)
        } else {
            s
        }
    }
}

/// Run `program args…` with extra environment, wait at most `limit` (then kill it), keep ≤ 1 MiB of
/// each stream.
pub async fn run(
    program: &str,
    args: &[String],
    env: &[(String, String)],
    limit: Duration,
) -> Result<Out> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().with_context(|| format!("{program}: could not start"))?;
    let (mut o, mut e) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    let work = async {
        let (mut ob, mut eb) = (Vec::new(), Vec::new());
        let read_o = async {
            let _ = (&mut o).take(OUT_CAP).read_to_end(&mut ob).await;
            let _ = tokio::io::copy(&mut o, &mut tokio::io::sink()).await;
        };
        let read_e = async {
            let _ = (&mut e).take(OUT_CAP).read_to_end(&mut eb).await;
            let _ = tokio::io::copy(&mut e, &mut tokio::io::sink()).await;
        };
        tokio::join!(read_o, read_e);
        let st = child.wait().await;
        (st, ob, eb)
    };
    match tokio::time::timeout(limit, work).await {
        Ok((st, ob, eb)) => {
            let st = st.with_context(|| format!("{program}: wait"))?;
            Ok(Out {
                ok: st.success(),
                code: st.code(),
                stdout: String::from_utf8_lossy(&ob).into_owned(),
                stderr: String::from_utf8_lossy(&eb).into_owned(),
            })
        }
        Err(_) => {
            bail!(
                "{program} {}: no answer within {} s",
                args.first().map_or("", String::as_str),
                limit.as_secs()
            )
        }
    }
}

/// `run` with string-slice arguments and no extra environment.
pub async fn run_args(program: &str, args: &[&str], limit: Duration) -> Result<Out> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    run(program, &args, &[], limit).await
}

/// Whether `program` is on `PATH`.
pub fn which(program: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(program)).find(|p| p.is_file())
}

/// `major.minor.patch` out of a version line (`container CLI version 1.5.0 (build: …)`).
pub fn version_in(line: &str) -> Option<(u32, u32, u32)> {
    line.split(|c: char| !(c.is_ascii_digit() || c == '.')).find_map(|w| {
        let mut it = w.split('.');
        let (a, b, c) = (
            it.next()?.parse().ok()?,
            it.next()?.parse().ok()?,
            it.next().unwrap_or("0").parse().ok()?,
        );
        Some((a, b, c))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(
            version_in("container CLI version 1.5.0 (build: release, commit: unspeci)"),
            Some((1, 5, 0))
        );
        assert_eq!(version_in("27.0"), Some((27, 0, 0)));
        assert_eq!(version_in("Docker version 28.3.2, build 578ccf6"), Some((28, 3, 2)));
        assert_eq!(version_in("no digits"), None);
    }

    #[tokio::test]
    async fn output_is_bounded_and_time_limited() {
        let o = run_args(
            "sh",
            &["-c", "head -c 3000000 /dev/zero; echo oops >&2; exit 3"],
            Duration::from_secs(20),
        )
        .await
        .unwrap();
        assert_eq!(
            (o.ok, o.code, o.stdout.len(), o.why()),
            (false, Some(3), 1 << 20, "oops".to_string())
        );
        let e =
            run_args("sleep", &["30"], Duration::from_millis(300)).await.unwrap_err().to_string();
        assert_eq!(e, "sleep 30: no answer within 0 s");
    }
}
