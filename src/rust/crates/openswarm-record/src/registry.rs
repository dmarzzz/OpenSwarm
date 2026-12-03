//! The trusted world registry: the only way a replay gets an executable world. A recording names a
//! world; the registry maps that name to a pinned program entry this binary trusts (the SDK's
//! `python -m openswarm.host <name>` resolved from the installed or checked-out SDK through
//! [`crate::world::resolve`], or a native world compiled into the engine) and verifies the source
//! digest the recording carries against the registry's own. Nothing from the recording (`world.
//! json`'s `argv` least of all) is ever executed. A world outside the registry (a custom
//! `path/to/world.py:Class`, a bundle) is refused on this path until M4 gives custom worlds their
//! own guests.

use std::path::{Path, PathBuf};

use openswarm_engine::{EchoWorld, World};
use openswarm_world_transport::{ProgramOptions, ProgramWorld};

use crate::{
    error::RecordError,
    world::{Hosts, RecordedWorld, WorldRecord},
};

/// What a registry entry runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The SDK's host runs the built-in world of that name (`via` `dev`, `installed` or
    /// `carried`).
    Sdk,
    /// A world compiled into the engine (`via` `native`).
    Native,
    /// A world in a guest (`via` `guest`): replayed only inside its registered deployment, by the
    /// Witness over the replay guest's stream; never started from this registry.
    Guest,
    /// A world file of the author's own in a Docker world container (`via` `docker`): the
    /// registry hashes the file again, requires the recording's digest, and builds the
    /// container command itself (no network, read-only, unprivileged); the recorded argv is
    /// never run.
    Container,
}

/// Where a world's source came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// `openswarm-prototype` (the imported Rust foundation and its Python SDK).
    Donor,
    /// The lab's port (`src/openswarm`), as C5 links it in.
    Lab,
    /// A world implemented in this canonical OpenSwarm repository.
    Project,
}

/// An entry: an explicit, unique world name and how it runs. A name is looked up exactly (no case
/// folding, no trimming, no prefixes): the donor's `echo` and the lab's `lab-echo` are different
/// worlds and never one name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// The world's name, as `world.json` names it.
    pub name: &'static str,
    /// How it runs.
    pub kind: Kind,
    /// Whose source it is.
    pub origin: Origin,
    /// What the SDK host or the engine calls it (the module name for an SDK world, the native
    /// world's id).
    pub target: &'static str,
}

/// The registry. SDK entries cover the installed built-ins, including all fourteen research worlds.
/// `native-echo` is the engine's compiled echo; `lab-echo` runs the distinct SDK research world.
pub const REGISTRY: &[Entry] = &[
    Entry { name: "market", kind: Kind::Sdk, origin: Origin::Donor, target: "market" },
    Entry { name: "commons", kind: Kind::Sdk, origin: Origin::Donor, target: "commons" },
    Entry { name: "echo", kind: Kind::Sdk, origin: Origin::Donor, target: "echo" },
    Entry { name: "sites", kind: Kind::Sdk, origin: Origin::Lab, target: "sites" },
    Entry { name: "jobs", kind: Kind::Sdk, origin: Origin::Lab, target: "jobs" },
    Entry { name: "recall", kind: Kind::Sdk, origin: Origin::Lab, target: "recall" },
    Entry { name: "blackout", kind: Kind::Sdk, origin: Origin::Lab, target: "blackout" },
    Entry { name: "relay", kind: Kind::Sdk, origin: Origin::Lab, target: "relay" },
    Entry { name: "assembly", kind: Kind::Sdk, origin: Origin::Lab, target: "assembly" },
    Entry { name: "dispatch", kind: Kind::Sdk, origin: Origin::Lab, target: "dispatch" },
    Entry { name: "escrow", kind: Kind::Sdk, origin: Origin::Lab, target: "escrow" },
    Entry { name: "audit", kind: Kind::Sdk, origin: Origin::Lab, target: "audit" },
    Entry { name: "quorum", kind: Kind::Sdk, origin: Origin::Lab, target: "quorum" },
    Entry { name: "wildfire", kind: Kind::Sdk, origin: Origin::Lab, target: "wildfire" },
    Entry { name: "dossier", kind: Kind::Sdk, origin: Origin::Lab, target: "dossier" },
    Entry { name: "lab-echo", kind: Kind::Sdk, origin: Origin::Lab, target: "lab-echo" },
    Entry { name: "cooperbench", kind: Kind::Sdk, origin: Origin::Project, target: "cooperbench" },
    Entry { name: "native-echo", kind: Kind::Native, origin: Origin::Donor, target: "echo" },
];

/// The entry named exactly `name`, when the registry has one and only one.
pub fn lookup(name: &str) -> Option<Entry> {
    let mut found = REGISTRY.iter().copied().filter(|e| e.name == name);
    match (found.next(), found.next()) {
        (Some(e), None) => Some(e),
        _ => None,
    }
}

/// The pinned source digest of a native world: the engine crate's version, which is what compiles
/// it in.
pub fn native_pin(name: &str) -> String {
    format!("native:{name}@openswarm-engine/{}", openswarm_engine::ENGINE_VERSION)
}

/// The refusal for a guest record replayed by `openswarm replay` (outside its deployment).
pub const GUEST_OUTSIDE_DEPLOYMENT: &str =
    "guest worlds replay only inside their registered deployment";

/// The refusal for a host program record given to [`crate::replay::verify_with`].
pub const SUPPLIED_GUEST_ONLY: &str =
    "a supplied world replays guest records only; host program worlds replay through the registry";

/// The refusal for a world the registry does not have.
pub const CUSTOM_WORLDS: &str = "custom worlds require dedicated world guests (M4)";

/// A world the registry resolved for a recording: what to start and the pin that matched.
#[derive(Debug, Clone)]
pub struct Resolved {
    /// The entry.
    pub entry: Entry,
    /// The program's argv from the registry (SDK worlds), empty for a native world.
    pub argv: Vec<String>,
    /// The digest both the recording and the registry agree on.
    pub source_sha256: String,
}

impl Resolved {
    /// How `replay.json` names the world.
    pub fn describe(&self) -> Vec<String> {
        match self.entry.kind {
            Kind::Sdk | Kind::Container => self.argv.clone(),
            Kind::Native => vec![format!("native:{}", self.entry.name)],
            Kind::Guest => vec![format!("guest:{}", self.entry.name)],
        }
    }

    /// Start the world. `log`: where a program's stderr goes.
    pub fn start(&self, log: Option<PathBuf>) -> Result<Box<dyn World>, RecordError> {
        match self.entry.kind {
            Kind::Native => match self.entry.target {
                "echo" => Ok(Box::new(EchoWorld::new())),
                other => Err(RecordError::World {
                    name: other.into(),
                    why: "no native world of that name".into(),
                    source: None,
                }),
            },
            Kind::Sdk | Kind::Container => {
                let w = ProgramWorld::spawn(
                    &self.argv,
                    ProgramOptions { stderr: log, ..Default::default() },
                )
                .map_err(|e| RecordError::World {
                    name: self.entry.name.into(),
                    why: format!("start the world program {:?}: {e}", self.argv),
                    source: Some(e),
                })?;
                Ok(Box::new(w))
            }
            Kind::Guest => Err(refuse(self.entry.name, GUEST_OUTSIDE_DEPLOYMENT)),
        }
    }
}

fn refuse(name: &str, why: impl Into<String>) -> RecordError {
    RecordError::WorldRegistry { name: crate::strict::cut(name, 120), why: why.into() }
}

/// [`resolve`] for a record of either profile: a guest record is refused here (it replays only
/// inside its registered deployment, through [`crate::replay::verify_with`]); `world.json` and
/// the manifest's copy must be the same profile and agree.
pub fn resolve_recorded(
    recorded: &RecordedWorld,
    manifest_world: Option<&RecordedWorld>,
    hosts: &Hosts,
) -> Result<Resolved, RecordError> {
    // the guest refusal first: it is what `openswarm replay` says about any guest record
    if let RecordedWorld::Guest(g) = recorded {
        return Err(refuse(&g.name, GUEST_OUTSIDE_DEPLOYMENT));
    }
    agree(recorded, manifest_world)?;
    match recorded {
        RecordedWorld::Guest(g) => Err(refuse(&g.name, GUEST_OUTSIDE_DEPLOYMENT)),
        RecordedWorld::Program(w) => {
            let m = match manifest_world {
                Some(RecordedWorld::Program(m)) => Some(m),
                _ => None,
            };
            resolve(w, m, hosts)
        }
    }
}

/// `world.json` and the manifest's copy, when there is one, name the same world the same way.
pub fn agree(
    recorded: &RecordedWorld,
    manifest_world: Option<&RecordedWorld>,
) -> Result<(), RecordError> {
    let same = match (recorded, manifest_world) {
        (_, None) => true,
        (RecordedWorld::Guest(a), Some(RecordedWorld::Guest(b))) => a == b,
        (RecordedWorld::Program(a), Some(RecordedWorld::Program(b))) => {
            a.name == b.name &&
                a.target == b.target &&
                a.via == b.via &&
                a.source_sha256 == b.source_sha256
        }
        _ => false,
    };
    if same {
        Ok(())
    } else {
        Err(refuse(recorded.name(), "manifest.json and world.json disagree about the world"))
    }
}

/// Resolve what a recording names through the registry, and check its source pin. `recorded` is
/// `world.json`; `manifest_world` is the manifest's copy of it when the manifest exists (the two
/// must agree).
pub fn resolve(
    recorded: &WorldRecord,
    manifest_world: Option<&WorldRecord>,
    hosts: &Hosts,
) -> Result<Resolved, RecordError> {
    if let Some(m) = manifest_world &&
        (m.name != recorded.name ||
            m.target != recorded.target ||
            m.via != recorded.via ||
            m.source_sha256 != recorded.source_sha256)
    {
        return Err(refuse(&recorded.name, "manifest.json and world.json disagree about the world"));
    }
    let kind = match recorded.via.as_str() {
        "docker" => return resolve_container(recorded, hosts),
        "dev" | "installed" | "carried" => Kind::Sdk,
        "native" => Kind::Native,
        "guest" => return Err(refuse(&recorded.name, GUEST_OUTSIDE_DEPLOYMENT)),
        other => {
            return Err(refuse(
                &recorded.name,
                format!(
                    "via {:?} is not dev, installed, carried, docker or native",
                    crate::strict::cut(other, 20)
                ),
            ));
        }
    };
    let Some(entry) = lookup(&recorded.name) else {
        return Err(refuse(&recorded.name, CUSTOM_WORLDS));
    };
    if entry.kind != kind {
        return Err(refuse(
            &recorded.name,
            format!(
                "via {:?} does not run the registry's {:?} world (ambiguous: refused)",
                recorded.via, entry.kind
            ),
        ));
    }
    if recorded.target != entry.target {
        return Err(refuse(
            &recorded.name,
            format!(
                "target {:?} is not the registry's {:?}: {CUSTOM_WORLDS}",
                crate::strict::cut(&recorded.target, 120),
                entry.target
            ),
        ));
    }
    let (argv, pin) = match kind {
        Kind::Native => (Vec::new(), native_pin(entry.name)),
        Kind::Guest => return Err(refuse(&recorded.name, GUEST_OUTSIDE_DEPLOYMENT)),
        Kind::Container => return resolve_container(recorded, hosts),
        Kind::Sdk => {
            let r = crate::world::resolve(entry.target, Path::new("/"), hosts).map_err(|e| {
                refuse(&recorded.name, format!("the registry cannot resolve it here: {e}"))
            })?;
            (r.argv, r.source_sha256)
        }
    };
    if pin != recorded.source_sha256 {
        return Err(refuse(
            &recorded.name,
            format!(
                "source digest mismatch: the recording says {}, the registry pins {pin}",
                crate::strict::cut(&recorded.source_sha256, 80)
            ),
        ));
    }
    Ok(Resolved { entry, argv, source_sha256: pin })
}

/// A `via` `docker` recording: the world file it names, hashed again with the SDK here; the
/// digest must be the recording's. The command is this registry's container command.
fn resolve_container(recorded: &WorldRecord, hosts: &Hosts) -> Result<Resolved, RecordError> {
    let r = crate::world::resolve(&recorded.target, Path::new("/"), hosts)
        .map_err(|e| refuse(&recorded.name, format!("the registry cannot resolve it here: {e}")))?;
    if r.source_sha256 != recorded.source_sha256 {
        return Err(refuse(
            &recorded.name,
            format!(
                "source digest mismatch: the recording says {}, the file and SDK here hash to {}",
                crate::strict::cut(&recorded.source_sha256, 80),
                r.source_sha256
            ),
        ));
    }
    let sdk = crate::world::sdk_package(hosts)
        .ok_or_else(|| refuse(&recorded.name, "no world SDK here to mount into the container"))?;
    let argv = crate::world::container_file_argv(&sdk, &r.target, 0, "", "openswarm.replay=1")
        .map_err(|e| refuse(&recorded.name, format!("{e}")))?;
    // one leaked name per replayed custom world (the registry's entries are static)
    let name: &'static str = Box::leak(recorded.name.clone().into_boxed_str());
    Ok(Resolved {
        entry: Entry { name, kind: Kind::Container, origin: Origin::Lab, target: "container" },
        argv,
        source_sha256: r.source_sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uv_only(n: &str) -> Option<PathBuf> {
        (n == "uv").then(|| PathBuf::from("/opt/uv"))
    }

    fn hosts() -> Hosts {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        Hosts { repo: Some(repo), carried: None, which: uv_only }
    }

    fn rec(name: &str, target: &str, via: &str, sha: &str) -> WorldRecord {
        WorldRecord {
            name: name.into(),
            target: target.into(),
            via: via.into(),
            argv: vec!["sh".into(), "-c".into(), "echo x > marker".into()],
            source_sha256: sha.into(),
            source_files: 0,
        }
    }

    #[test]
    fn names_are_explicit_and_unique() {
        let mut names: Vec<&str> = REGISTRY.iter().map(|e| e.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), REGISTRY.len(), "a registry name appears twice");
        assert_eq!(lookup("echo").map(|e| (e.kind, e.origin)), Some((Kind::Sdk, Origin::Donor)));
        assert_eq!(lookup("lab-echo").map(|e| (e.kind, e.origin)), Some((Kind::Sdk, Origin::Lab)));
        assert_eq!(lookup("native-echo").map(|e| e.target), Some("echo"));
        for ambiguous in ["Echo", " echo", "echo ", "echo:1", "lab-echo/", "", "native:echo"] {
            assert!(lookup(ambiguous).is_none(), "{ambiguous:?} must not resolve");
        }
    }

    #[test]
    fn native_worlds_resolve_by_pin_and_never_use_recorded_argv() {
        let r = resolve(
            &rec("native-echo", "echo", "native", &native_pin("native-echo")),
            None,
            &hosts(),
        )
        .unwrap();
        assert_eq!(r.entry.kind, Kind::Native);
        assert!(r.argv.is_empty());
        assert_eq!(r.describe(), ["native:native-echo"]);
        assert!(r.start(None).is_ok());
        let e = resolve(&rec("native-echo", "echo", "native", "sha256:0000"), None, &hosts())
            .unwrap_err();
        assert!(e.to_string().contains("source digest mismatch"), "{e}");
        // the donor's echo under via native, or the native one under via dev: ambiguous, refused
        let e = resolve(&rec("echo", "echo", "native", &native_pin("echo")), None, &hosts())
            .unwrap_err();
        assert!(e.to_string().contains("ambiguous"), "{e}");
        let e = resolve(&rec("native-echo", "echo", "dev", "x"), None, &hosts()).unwrap_err();
        assert!(e.to_string().contains("ambiguous"), "{e}");
    }

    #[test]
    fn sdk_worlds_take_the_registry_program_and_check_the_pin() {
        let pinned = crate::world::resolve("market", Path::new("/"), &hosts()).unwrap();
        let r = resolve(&rec("market", "market", "dev", &pinned.source_sha256), None, &hosts())
            .unwrap();
        assert_eq!(r.argv, pinned.argv);
        assert_eq!(r.argv[0], "/opt/uv");
        let e =
            resolve(&rec("market", "market", "dev", "sha256:beef"), None, &hosts()).unwrap_err();
        assert!(matches!(&e, RecordError::WorldRegistry { name, .. } if name == "market"), "{e}");
        assert!(e.to_string().contains("the registry pins sha256:"), "{e}");
        // a manifest that disagrees with world.json
        let m = rec("market", "market", "installed", &pinned.source_sha256);
        let e = resolve(&rec("market", "market", "dev", &pinned.source_sha256), Some(&m), &hosts())
            .unwrap_err();
        assert!(e.to_string().contains("disagree"), "{e}");
    }

    #[test]
    fn every_builtin_resolves_to_its_pinned_sdk_program() {
        for name in crate::world::BUILTIN {
            let pinned = crate::world::resolve(name, Path::new("/"), &hosts()).unwrap();
            let recorded = rec(name, name, "dev", &pinned.source_sha256);
            let resolved = resolve(&recorded, None, &hosts()).unwrap();
            assert_eq!(resolved.entry.kind, Kind::Sdk);
            assert_eq!(resolved.argv, pinned.argv);
            assert_eq!(resolved.argv.last().unwrap(), name);
            assert_ne!(resolved.argv, recorded.argv);
        }
    }

    #[test]
    fn a_docker_world_is_hashed_again_and_runs_in_the_registry_container() {
        let dir = std::env::temp_dir().join(format!("osw-registry-docker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mine.py");
        std::fs::write(
            &file,
            "from openswarm.world import World\n\nclass Mine(World):\n    name = 'mine'\n",
        )
        .unwrap();
        let target = format!("{}:Mine", file.canonicalize().unwrap().display());
        let pinned = crate::world::resolve(&target, Path::new("/"), &hosts()).unwrap();
        let recorded = rec("mine.py:Mine", &target, "docker", &pinned.source_sha256);
        let r = resolve(&recorded, None, &hosts()).unwrap();
        assert_eq!(r.entry.kind, Kind::Container);
        // the registry's command, never the recorded one
        assert_ne!(r.argv, recorded.argv);
        let line = r.argv.join(" ");
        for want in [
            "run --rm -i",
            "--network none",
            "--read-only",
            "--cap-drop ALL",
            "--user 65534:65534",
            "/world/mine.py:Mine",
        ] {
            assert!(line.contains(want), "{want}: {line}");
        }
        assert!(
            line.contains(&format!("{}:/world:ro", dir.canonicalize().unwrap().display())),
            "{line}"
        );
        // the file changed since the run: refused
        std::fs::write(
            &file,
            "from openswarm.world import World\n\nclass Mine(World):\n    name = 'other'\n",
        )
        .unwrap();
        let e = resolve(&recorded, None, &hosts()).unwrap_err();
        assert!(e.to_string().contains("source digest mismatch"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worlds_outside_the_registry_are_refused_for_m4() {
        for (name, target, via) in [
            ("worlds/mine.py:Mine", "/abs/worlds/mine.py:Mine", "dev"),
            ("chess", "chess", "installed"),
            ("market", "/tmp/market.py:Market", "dev"),
            ("market", "market", "bundle"),
            ("Market", "market", "dev"),
        ] {
            let e = resolve(&rec(name, target, via, "x"), None, &hosts()).unwrap_err();
            assert!(matches!(e, RecordError::WorldRegistry { .. }), "{name}: {e}");
            if via != "bundle" {
                assert!(e.to_string().contains(CUSTOM_WORLDS), "{name}: {e}");
            }
        }
    }
}
