//! Privileged helper entry point; never installed setuid.
//!
//! `openswarm-lifecycle-helper <registration.json>` serves; `… sweep <registration.json>` observes
//! template/clone ownership records; `… recover <registration.json>` reclaims them by record
//! (RUST_SNAPSHOTS.md §4). Recovery runs only while no helper serves the registration.
//!
//! The private operator opt-in `OPENSWARM_LIFECYCLE_STARTUP_PROFILE=1` retains startup diagnostics
//! under the registration's evidence/timings directory. Every other value keeps the ordinary
//! unobserved daemon. This is not a public spec option or a resource sampler.
fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let usage = "usage: openswarm-lifecycle-helper [sweep|recover] /root/registered-run.json";
    match args.as_slice() {
        [config] => {
            let path = std::path::Path::new(config);
            if std::env::var_os("OPENSWARM_LIFECYCLE_STARTUP_PROFILE").as_deref() ==
                Some(std::ffi::OsStr::new("1"))
            {
                openswarm_lifecycle::daemon::run_retained(path)
            } else {
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()?
                    .block_on(openswarm_lifecycle::daemon::run(path))
            }
        }
        [verb, config] if verb == "sweep" || verb == "recover" => {
            let path = std::path::PathBuf::from(config);
            let reclaim = verb == "recover";
            openswarm_lifecycle::daemon::recovery(&path, reclaim)
        }
        _ => anyhow::bail!(usage),
    }
}
