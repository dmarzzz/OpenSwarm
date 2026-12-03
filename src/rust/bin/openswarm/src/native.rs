//! The native composition (RUST_SERVICE_COMPOSITION.md, RUST_NATIVE_CONTROLLER.md): root
//! registration of a run and the nonroot controller that attaches to it.
//!
//! - [`descriptor`]: the root-owned public deployment descriptor and its admission predicate.
//! - [`peers`]: the one source of every expected peer, built from `NativeRoleUids`.
//! - [`client`]: typed clients per endpoint; the helper, Witness and gateway-admin seams.
//! - [`controller`]: `openswarm run --deployment`: admit, attach, drive, evidence.
//! - [`register`]: `openswarm native register|plan|accounts`.

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::Result;
use clap::Subcommand;

mod artifact_workers;
pub mod client;
pub mod controller;
pub mod descriptor;
pub mod gateway;
pub(crate) mod kit;
pub mod lifecycle;
pub mod peers;
pub mod register;
pub mod world;

/// The refusal when a firecracker spec runs without `--deployment`.
pub const NO_FALLBACK: &str = "sandbox.kind = \"firecracker\" needs a registered deployment: `openswarm run \
                               --deployment /etc/openswarm/deployments/<run>/deployment.json <spec>`; there is \
                               no fallback to the same-UID development path";

/// `openswarm native <sub>`.
#[derive(Subcommand)]
pub enum NativeCmd {
    /// Reuse pinned native build artifacts and fork run settings without rebuilding images.
    Kit {
        #[command(subcommand)]
        sub: kit::KitCmd,
    },
    /// Register a run as root: pin artifacts, freeze recipes, write the root-owned descriptor,
    /// seal the secrets, render the fixed units. Linux and uid 0 only; no cloud calls.
    Register {
        /// The operator's registration input (src/native/registration.example.toml).
        #[arg(long)]
        input: PathBuf,
    },
    /// Render what `register` would write, under a directory, as any user: no secrets, no
    /// ownership. For review and tests.
    Plan {
        #[arg(long)]
        input: PathBuf,
        /// Files land at `<out>/<absolute path>`.
        #[arg(long)]
        out: PathBuf,
    },
    /// Print the users, groups and memberships `src/native/bootstrap.sh` creates for the input.
    Accounts {
        #[arg(long)]
        input: PathBuf,
    },
    /// Serve the registered gateway: descriptor, pinned `gateway.json` and sealed tag secret from
    /// the registry; the registered model and admin sockets behind C10's guarded listeners.
    /// Linux and the registered gateway uid only.
    Gateway {
        /// The registry directory (`/etc/openswarm/deployments/<run>`).
        #[arg(long)]
        deployment: PathBuf,
    },
    /// Validate a descriptor and print its public summary (never a secret path's contents).
    Inspect {
        descriptor: PathBuf,
        /// Shape checks only, for a descriptor outside a root-owned registry (never native).
        #[arg(long)]
        development: bool,
    },
}

fn load_input(path: &Path) -> Result<register::Input> {
    let text = crate::resolved::read_spec(path)?;
    register::parse_input(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
}

fn plan_from(path: &Path, sealed: bool, profile: bool) -> Result<register::Plan> {
    let names = if sealed {
        ["register.inputs", "register.hash-artifacts", "register.plan"]
    } else {
        ["accounts.inputs", "accounts.hash-artifacts", "accounts.plan"]
    };
    let (input, spec) = setup_timed(names[0], profile, || {
        let input = load_input(path)?;
        let spec = crate::resolved::read_spec(&input.spec)?.into_bytes();
        Ok((input, spec))
    })?;
    let digests = setup_timed(names[1], profile, || Ok(register::hash_artifacts(&input, sealed)?))?;
    setup_timed(names[2], profile, || {
        let admission = register::load_admission(&input.admission)?;
        // The world drive is read once, on one descriptor, under the same sealed rule as artifacts.
        let drive = match &input.world.bundle {
            Some(b) => Some(register::read_world_drive(&b.drive, sealed)?),
            None => None,
        };
        Ok(register::plan_with_drive(input, spec, digests, admission, drive)?)
    })
}

/// Advisory setup spans use only call-site names and elapsed monotonic time. Bootstrap opts in;
/// this does not change stdout, validation or the returned error. A broken stderr is ignored.
fn setup_timed<T>(
    operation: &'static str,
    enabled: bool,
    action: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if !enabled {
        return action();
    }
    let started = Instant::now();
    let result = action();
    write_setup_timing(
        &mut io::stderr().lock(),
        operation,
        started.elapsed().as_nanos(),
        result.is_ok(),
    );
    result
}

fn write_setup_timing(
    writer: &mut impl Write,
    operation: &'static str,
    elapsed_ns: u128,
    ok: bool,
) {
    let outcome = if ok { "ok" } else { "failed" };
    let _ = writeln!(writer, "OSW_SETUP_V1 {operation} {elapsed_ns} {outcome}");
}

/// Dispatch; exit code.
pub fn run(cmd: NativeCmd) -> Result<i32> {
    match cmd {
        NativeCmd::Kit { sub } => {
            let profile = std::env::var_os("OPENSWARM_SETUP_PROFILE").is_some_and(|v| v == "1");
            let operation = match &sub {
                kit::KitCmd::Verify { .. } => Some("kit.verify"),
                kit::KitCmd::Prepare { .. } => Some("kit.prepare"),
                _ => None,
            };
            if let Some(operation) = operation {
                setup_timed(operation, profile, || kit::run(sub))?;
            } else {
                kit::run(sub)?;
            }
            Ok(0)
        }
        NativeCmd::Register { input } => {
            let own = tokio::runtime::Runtime::new()?.block_on(async { controller::own_uid() })?;
            if own != 0 {
                // refused before any artifact is opened; the typed error names the uid
                anyhow::bail!("{}", register::RegisterError::NotRoot(own));
            }
            let profile = std::env::var_os("OPENSWARM_SETUP_PROFILE").is_some_and(|v| v == "1");
            let p = plan_from(&input, true, profile)?;
            let r =
                setup_timed("register.write-files", profile, || Ok(register::register(&p, own)?))?;
            println!("{}", serde_json::to_string_pretty(&r)?);
            Ok(0)
        }
        NativeCmd::Plan { input, out } => {
            let p = plan_from(&input, false, false)?;
            let written = register::write_dry_run(&p, &out)?;
            for w in &written {
                println!("{}", w.display());
            }
            eprintln!(
                "openswarm native plan: {} files under {} (no secrets, no ownership)",
                written.len(),
                out.display()
            );
            Ok(0)
        }
        NativeCmd::Accounts { input } => {
            let profile = std::env::var_os("OPENSWARM_SETUP_PROFILE").is_some_and(|v| v == "1");
            let p = plan_from(&input, false, profile)?;
            print!("{}", register::accounts_text(&p));
            Ok(0)
        }
        NativeCmd::Gateway { deployment } => {
            gateway::run_registered(&deployment)?;
            Ok(0)
        }
        NativeCmd::Inspect { descriptor, development } => {
            let trust = if development {
                descriptor::FileTrust::Development
            } else {
                descriptor::FileTrust::RootOwned
            };
            match descriptor::Descriptor::read(&descriptor, trust) {
                Ok(descriptor::SealedDescriptor { descriptor: d, facts, dir: _ }) => {
                    let peers = peers::Peers::native(&d).map(|p| {
                        (
                            p.roles().uid(openswarm_service_auth::ServiceRole::Coordinator),
                            format!("{:?}", p.profile()),
                        )
                    });
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": true,
                            "run_id": d.run_id,
                            "spec_digest": d.spec_digest,
                            "coordinator_uid": peers.map_err(|e| e.to_string()),
                            "recipes": d.recipes.len(),
                            "edge_slots": d.edge_slots.len(),
                            "endpoints": d.sockets.keys().collect::<Vec<_>>(),
                            "file": facts,
                        })
                    );
                    Ok(0)
                }
                Err(e) => {
                    println!("{}", serde_json::json!({ "ok": false, "error": e.to_string() }));
                    Ok(1)
                }
            }
        }
    }
}

#[cfg(test)]
mod setup_timing_tests {
    use super::*;

    #[test]
    fn failed_diagnostic_write_preserves_operation_result() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        write_setup_timing(&mut Broken, "accounts.inputs", 12, false);
        let mut bytes = Vec::new();
        write_setup_timing(&mut bytes, "accounts.inputs", 12, false);
        assert_eq!(bytes, b"OSW_SETUP_V1 accounts.inputs 12 failed\n");
        let error = setup_timed::<()>("accounts.inputs", false, || {
            Err(io::Error::from(io::ErrorKind::PermissionDenied).into())
        })
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
