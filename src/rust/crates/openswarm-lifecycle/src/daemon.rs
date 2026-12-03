//! Linux root daemon. Root registration is the only source of filesystem authority.

use crate::{
    config::Config,
    fs::Directory,
    native::NativeFactory,
    server::{self, Service},
    startup::retention::{Control, PreparationStage, Session},
    store::DiskStore,
};
use anyhow::{bail, Context, Result};
use std::{
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::Path,
    sync::Arc,
    time::Instant,
};
use tokio::net::UnixListener;

/// Explicit mode of control.sock and stop.sock; set after bind, never left to the umask.
const SOCKET_MODE: u32 = 0o660;

/// Owner of both helper sockets: root, group = the registered lifecycle endpoint group.
/// The group grants filesystem reachability only; peers are authorized by SO_PEERCRED UID.
fn endpoint_owner(config: &Config) -> (u32, u32) {
    (0, config.endpoint_gid)
}

/// Readback of a stale endpoint: exactly the owner, mode and shape `run` creates.
fn trusted_endpoint(meta: &std::fs::Metadata, (uid, gid): (u32, u32)) -> bool {
    meta.uid() == uid &&
        meta.gid() == gid &&
        meta.nlink() == 1 &&
        meta.file_type().is_socket() &&
        meta.mode() & 0o777 == SOCKET_MODE
}

/// Run one frozen registration. SIGINT/SIGTERM stop admission, kill, and drain owned VMs.
pub async fn run(path: &Path) -> Result<()> {
    run_inner(path, None, None).await
}

/// Opt-in native entrypoint with bounded, private START/Ready and preparation diagnostics.
/// The binary selects this only for the private operator environment setting
/// `OPENSWARM_LIFECYCLE_STARTUP_PROFILE=1`; its default remains [`run`].
/// This synchronous composition owns the runtime and blocking writer thread. Runtime shutdown
/// drops producers before the writer's final drain and join, including on unwinding. A stuck
/// kernel write can delay that join; it is never detached or reported as complete. Diagnostic
/// failure does not change lifecycle results. Call outside an existing async runtime.
pub fn run_retained(path: &Path) -> Result<()> {
    let origin = Instant::now();
    // Invalid registration has no trusted retention destination. Preserve its original error.
    let config = Arc::new(Config::load(path)?);
    let loaded = origin.elapsed();
    let (session, observer) = Session::start(&config, origin);
    session.control.configured(loaded);
    let result = (|| {
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
        runtime.block_on(run_config(path, config, None, Some(observer), Some(&session.control)))
        // Runtime drops here, outside the executor and before Session is finished or dropped.
    })();
    session.finish(result.is_ok());
    result
}

/// Run with a caller-owned, optional helper self-sampler. The caller must run
/// [`crate::sampling::Task`] on an owned blocking thread and retain/join that thread
/// outside the async executor. This function never joins it or reads diagnostic files.
/// Every return or cancellation requests sampling stop; diagnostic refusal does not
/// change the helper's lifecycle result. No installed unit enables sampling yet.
pub fn run_with_sampling(
    path: &Path,
    control: crate::sampling::Control,
) -> impl std::future::Future<Output = Result<()>> + '_ {
    // Construct before polling: dropping an unpolled future must also stop the worker.
    let mut guard = control.guard();
    async move {
        let result = run_inner(path, Some(&guard), None).await;
        guard.finished(result.is_ok());
        result
    }
}

/// Run with optional bounded START/first-Ready observation. No task or writer is created;
/// the caller owns the receiver and retention. The binary's private opt-in uses [`run_retained`].
/// Template construction before service admission is not covered. Queue loss never changes
/// lifecycle results; shutdown/cancellation is not proof that every diagnostic was delivered.
pub async fn run_with_startup_observer(
    path: &Path,
    observer: crate::startup::Observer,
) -> Result<()> {
    run_inner(path, None, Some(observer)).await
}

async fn run_inner(
    path: &Path,
    sampling: Option<&crate::sampling::Guard>,
    startup: Option<crate::startup::Observer>,
) -> Result<()> {
    let config = Arc::new(Config::load(path)?);
    run_config(path, config, sampling, startup, None).await
}

async fn run_config(
    path: &Path,
    config: Arc<Config>,
    sampling: Option<&crate::sampling::Guard>,
    startup: Option<crate::startup::Observer>,
    retention: Option<&Control>,
) -> Result<()> {
    if let Some(sampling) = sampling {
        // Run/PID binding and channel admission only. Reader construction and every
        // clock, procfs and cgroup read happen on the caller's blocking sampler task.
        sampling.activate(&config.run);
    }
    let preparing = retention.map(|control| control.begin(PreparationStage::StoreOpen));
    let socket_dir = Directory::root(&config.socket_dir)?;
    let store = Arc::new(DiskStore::open(&config)?);
    if let Some(preparing) = preparing {
        preparing.complete();
    }
    let owned = config.clone();
    let preparing = retention.map(|control| control.begin(PreparationStage::OwnershipReadback));
    // §4 restart rule: any template/clone ownership record left by a dead helper blocks
    // admission until `openswarm-lifecycle-helper recover` resolves it; there is no override.
    let roots = crate::ownership::Roots::native(
        &config.jail_base,
        config.jail_base.join(format!("sealed-{}", config.digest()?.as_str())).join("ip"),
    );
    let (records, unreadable) = crate::ownership::list(&roots)?;
    if !records.is_empty() || !unreadable.is_empty() {
        bail!(
            "{} ownership record(s) and {} unreadable from a previous helper: run \
             `openswarm-lifecycle-helper recover {}` first",
            records.len(),
            unreadable.len(),
            path.display()
        );
    }
    if let Some(preparing) = preparing {
        preparing.complete();
    }
    let preparing = retention.map(|control| control.begin(PreparationStage::NativeFactoryLoad));
    let mut profile = retention.map(|control| Box::new(control.factory()));
    let (factory, mut profile) = tokio::task::spawn_blocking(move || {
        if let Some(profile) = &mut profile {
            profile.enter();
        }
        let result = NativeFactory::load(owned, profile.as_deref_mut());
        if let Some(profile) = &mut profile {
            profile.finish(result.is_ok());
        }
        (result, profile)
    })
    .await?;
    if let Some(profile) = &mut profile {
        profile.returned();
    }
    // Offer even a failed load before propagating its original error. If the awaiting future
    // is cancelled, the blocking worker still owns its profile and cannot claim async return.
    drop(profile);
    let factory = factory?;
    if let Some(preparing) = preparing {
        preparing.complete();
    }
    // Root-listed templates (docs/RUST_SNAPSHOTS.md §1) are built before admission opens. A
    // template that fails is not published: warm START for its recipe refuses, cold is unchanged.
    let preparing = retention.map(|control| control.begin(PreparationStage::Templates));
    let failures = factory.build_templates().await;
    if let Some(preparing) = preparing {
        preparing.finish(failures.is_empty());
    }
    for failure in failures {
        eprintln!("openswarm-lifecycle-helper: {failure}");
    }
    let preparing = retention.map(|control| control.begin(PreparationStage::ServiceAdmission));
    let service = match startup {
        Some(observer) => {
            Service::new_observed(config.clone(), Arc::new(factory), store, Some(observer))?
        }
        None => Service::new(config.clone(), Arc::new(factory), store)?,
    };
    let bind = |name: &str| -> Result<UnixListener> {
        let path = socket_dir.path().join(name);
        // The retained run lock proves no live helper owns these two fixed names.
        // Only exact root-created endpoints may be replaced, never arbitrary entries.
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if trusted_endpoint(&meta, endpoint_owner(&config)) => {
                std::fs::remove_file(&path)?
            }
            Ok(_) => bail!("untrusted entry at registered helper socket"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let listener = UnixListener::bind(&path).context("bind registered helper socket")?;
        let (uid, gid) = endpoint_owner(&config);
        std::os::unix::fs::chown(&path, Some(uid), Some(gid))?;
        // Explicit: never inherit the service umask (0022) for the bound socket's mode.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(SOCKET_MODE))?;
        Ok(listener)
    };
    let normal = bind("control.sock")?;
    let emergency = bind("stop.sock")?;
    if let Some(preparing) = preparing {
        preparing.complete();
    }
    let stop = async {
        #[cfg(unix)]
        {
            if let Ok(mut term) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
            }
        }
    };
    let result = server::serve(service, normal, emergency, stop).await;
    if result.is_ok() {
        std::fs::remove_file(socket_dir.path().join("control.sock"))?;
        std::fs::remove_file(socket_dir.path().join("stop.sock"))?;
    }
    result
}

/// `sweep` (observe-only) or `recover` (reclaim by record) for one frozen registration. Run only
/// while no helper runs for it; prints the JSON report and fails unless it is clean.
pub fn recovery(path: &Path, reclaim: bool) -> Result<()> {
    let config = Config::load(path)?;
    // The helper's own run lock: recovery never runs beside a live helper.
    let _lock = Directory::root(&config.state_dir)?.lock()?;
    let roots = crate::ownership::Roots::native(
        &config.jail_base,
        config.jail_base.join(format!("sealed-{}", config.digest()?.as_str())).join("ip"),
    );
    let report =
        if reclaim { crate::ownership::recover(&roots)? } else { crate::ownership::sweep(&roots)? };
    println!("{}", serde_json::to_string(&report)?);
    if !report.clean() {
        bail!("ownership unresolved: {:?} {:?}", report.unresolved, report.unreadable);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_group_is_registered_gid_and_readback_agrees() {
        let mut config = (*crate::server::tests::config()).clone();
        config.endpoint_gid = config.coordinator_uid.wrapping_add(20000);
        let owner = endpoint_owner(&config);
        assert_eq!(owner, (0, config.endpoint_gid));
        assert_ne!(owner.1, config.coordinator_uid);
        let dir = std::env::temp_dir().join(format!(
            "lifecycle-endpoint-{}-{}",
            std::process::id(),
            hex::encode(rand::random::<[u8; 4]>())
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("control.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(SOCKET_MODE)).unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        // Nonroot test: the readback accepts exactly the (uid, gid) the chown would apply.
        let applied = (meta.uid(), meta.gid());
        assert!(trusted_endpoint(&meta, applied));
        assert!(!trusted_endpoint(&meta, (applied.0, applied.1.wrapping_add(1))));
        assert!(!trusted_endpoint(&meta, (applied.0.wrapping_add(1), applied.1)));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let umask_like = std::fs::symlink_metadata(&path).unwrap();
        assert!(!trusted_endpoint(&umask_like, applied));
        if crate::fs::root_uid() == 0 {
            std::os::unix::fs::chown(&path, Some(owner.0), Some(owner.1)).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(SOCKET_MODE)).unwrap();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            assert!(trusted_endpoint(&meta, endpoint_owner(&config)));
            assert!(!trusted_endpoint(&meta, (0, config.coordinator_uid)));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
