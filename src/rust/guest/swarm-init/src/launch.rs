//! The launch table (`docs/RUST_GUEST.md` §2): the argv shapes compiled into init. A launch names a
//! manifest row whose executable it runs; the runner may only pick a launch by id and supply the
//! prompt. Pure.

use crate::{
    manifest::Manifest,
    settings::{Settings, DUMMY_KEY, PROMPT_DIR, WORK},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launch {
    Nanocodex,
    Scripted,
    Hostile,
    Command,
}

/// The placeholders a `command` template may use, each as a whole argument.
pub const PLACEHOLDERS: &[&str] = &[
    "{prompt}",
    "{prompt_file}",
    "{model}",
    "{base_url}",
    "{api_key}",
    "{cwd}",
    "{agent}",
    "{episode}",
];

impl Launch {
    pub fn from_id(id: &str) -> Option<Launch> {
        Some(match id {
            "nanocodex" => Launch::Nanocodex,
            "scripted" => Launch::Scripted,
            "hostile" => Launch::Hostile,
            "command" => Launch::Command,
            _ => return None,
        })
    }

    pub fn id(self) -> &'static str {
        match self {
            Launch::Nanocodex => "nanocodex",
            Launch::Scripted => "scripted",
            Launch::Hostile => "hostile",
            Launch::Command => "command",
        }
    }

    /// The launch the recipe's `client`/`policy` settings mean; the runner must ask for exactly
    /// this one.
    pub fn of_settings(s: &Settings) -> Launch {
        match (s.client.as_str(), s.policy.as_str()) {
            ("nanocodex", _) => Launch::Nanocodex,
            ("command", _) => Launch::Command,
            (_, "hostile") => Launch::Hostile,
            _ => Launch::Scripted,
        }
    }

    /// The manifest row this launch execs.
    pub fn row_id(self, s: &Settings) -> Result<&str, String> {
        Ok(match self {
            Launch::Nanocodex => "nanocodex",
            Launch::Scripted | Launch::Hostile => "swarm",
            Launch::Command => {
                s.command_row.as_deref().ok_or("a command launch needs command_row")?
            }
        })
    }

    /// Where init writes the prompt for `{prompt_file}`.
    pub fn prompt_file(episode: u32) -> String {
        format!("{PROMPT_DIR}/episode-{episode}.md")
    }
}

fn base_url() -> String {
    format!("http://{}/v1", openswarm_proto::GUEST_EDGE_ADDR)
}

/// The argv for `launch` in episode `episode`; `argv[0]` is always the manifest row's path (what
/// gets exec'd is the opened descriptor of that row, never this string). Refuses a template whose
/// first element is not the row's path or that embeds a placeholder inside a larger argument.
pub fn argv(
    launch: Launch,
    s: &Settings,
    m: &Manifest,
    prompt: &str,
    episode: u32,
) -> Result<Vec<String>, String> {
    let row = m.row(launch.row_id(s)?)?;
    let exe = row.path.clone();
    Ok(match launch {
        Launch::Nanocodex => {
            let model =
                s.model.as_deref().ok_or("client nanocodex needs a model (agents.model)")?;
            let mut a: Vec<String> = [
                exe.as_str(),
                "--local",
                "run",
                "--api-key",
                DUMMY_KEY,
                "--api-base-url",
                &base_url(),
                "--responses-transport",
                "https",
                "--model",
                model,
                "--thinking",
                &s.thinking,
                "--cwd",
                WORK,
                "--mcp-defaults",
                "false",
                "--mcp-codex-config",
                "false",
                "--browser=none",
                "--image-generation",
                "false",
                "--subagents",
                "false",
                "--web-search",
                "false",
                "--rollouts",
                "false",
                "--memory",
                "false",
                "--store-responses",
                "false",
            ]
            .iter()
            .map(|x| x.to_string())
            .collect();
            a.push(prompt.into());
            a
        }
        Launch::Scripted => vec![exe, "play".into(), "--policy".into(), s.policy.clone()],
        Launch::Hostile => vec![exe, "attack".into()],
        Launch::Command => {
            let t = s.command.as_deref().ok_or("a command launch needs a template")?;
            if t[0] != exe {
                return Err(format!(
                    "command template runs {:?}, not the command_row's {exe:?}",
                    t[0]
                ));
            }
            fill_template(t, s, prompt, &Launch::prompt_file(episode), episode)?
        }
    })
}

/// Fill a template: a placeholder must be the whole argument (`runner.rs` once substituted inside
/// arguments, which put message bytes from other agents into shell code); an argument that contains
/// a placeholder and more is refused.
pub fn fill_template(
    t: &[String],
    s: &Settings,
    prompt: &str,
    prompt_file: &str,
    episode: u32,
) -> Result<Vec<String>, String> {
    t.iter()
        .map(|a| {
            Ok(match a.as_str() {
                "{prompt}" => prompt.to_string(),
                "{prompt_file}" => prompt_file.to_string(),
                "{model}" => s.model.clone().unwrap_or_default(),
                "{base_url}" => base_url(),
                "{api_key}" => DUMMY_KEY.to_string(),
                "{cwd}" => WORK.to_string(),
                "{agent}" => s.short_agent().to_string(),
                "{episode}" => episode.to_string(),
                other if PLACEHOLDERS.iter().any(|p| other.contains(p)) => {
                    return Err(format!("template argument {other:?} embeds a placeholder; a placeholder must be the whole argument"));
                }
                other => other.to_string(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn settings(pairs: &[(&str, &str)]) -> Settings {
        let mut all = vec![
            ("OPENSWARM_AGENT", "local/agent-1"),
            ("OPENSWARM_MEM_MIB", "512"),
            ("OPENSWARM_CPU_QUOTA", "50000 100000"),
            ("OPENSWARM_PIDS", "256"),
            ("OPENSWARM_WORK_MIB", "128"),
            ("OPENSWARM_TMP_MIB", "64"),
        ];
        all.extend_from_slice(pairs);
        let env =
            crate::settings::from_env(all.iter().map(|(k, v)| (k.to_string(), v.to_string())))
                .unwrap();
        Settings::resolve(BTreeMap::new(), env).unwrap()
    }

    fn manifest() -> Manifest {
        Manifest::parse(
            format!(
                r#"{{"v":1,"arch":"{}","rows":{{"swarm":{{"path":"/usr/local/bin/swarm","sha256":"{}"}},"nanocodex":{{"path":"/usr/local/bin/nanocodex","sha256":"{}"}},"sh":{{"path":"/usr/bin/dash","sha256":"{}"}}}}}}"#,
                crate::manifest::ARCH,
                "a".repeat(64),
                "b".repeat(64),
                "c".repeat(64)
            )
            .as_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn launches_map_to_rows() {
        let s = settings(&[]);
        assert_eq!(Launch::of_settings(&s), Launch::Scripted);
        assert_eq!(
            Launch::of_settings(&settings(&[("OPENSWARM_POLICY", "hostile")])),
            Launch::Hostile
        );
        assert_eq!(Launch::Scripted.row_id(&s).unwrap(), "swarm");
        assert_eq!(Launch::Hostile.row_id(&s).unwrap(), "swarm");
        assert_eq!(Launch::Nanocodex.row_id(&s).unwrap(), "nanocodex");
        assert!(Launch::Command.row_id(&s).is_err());
        assert_eq!(Launch::from_id("nanocodex"), Some(Launch::Nanocodex));
        assert_eq!(Launch::from_id("sh"), None, "a row is not a launch");
    }

    #[test]
    fn nanocodex_argv_is_the_pinned_shape() {
        let s = settings(&[("OPENSWARM_CLIENT", "nanocodex"), ("OPENSWARM_MODEL", "luna")]);
        let a = argv(Launch::Nanocodex, &s, &manifest(), "the prompt", 1).unwrap();
        assert_eq!(&a[..3], ["/usr/local/bin/nanocodex", "--local", "run"]);
        assert!(a.windows(2).any(|w| w == ["--api-base-url", "http://127.0.0.1:4000/v1"]));
        assert!(a.windows(2).any(|w| w == ["--api-key", DUMMY_KEY]));
        assert!(a.windows(2).any(|w| w == ["--model", "luna"]));
        assert!(a.windows(2).any(|w| w == ["--cwd", "/work"]));
        assert!(a.contains(&"--browser=none".to_string()));
        assert_eq!(a.last().unwrap(), "the prompt");
        let no_model = settings(&[("OPENSWARM_CLIENT", "nanocodex")]);
        assert!(argv(Launch::Nanocodex, &no_model, &manifest(), "p", 1)
            .unwrap_err()
            .contains("needs a model"));
        assert_eq!(
            argv(Launch::Scripted, &s, &manifest(), "", 1).unwrap(),
            ["/usr/local/bin/swarm", "play", "--policy", "greedy"]
        );
        assert_eq!(
            argv(Launch::Hostile, &s, &manifest(), "", 1).unwrap(),
            ["/usr/local/bin/swarm", "attack"]
        );
    }

    #[test]
    fn templates_fill_whole_arguments_only() {
        let s = settings(&[
            ("OPENSWARM_CLIENT", "command"),
            ("OPENSWARM_COMMAND_ROW", "sh"),
            ("OPENSWARM_MODEL", "m"),
            (
                "OPENSWARM_COMMAND",
                r#"["/usr/bin/dash","-c","echo","{prompt}","{prompt_file}","{model}","{episode}","{agent}"]"#,
            ),
        ]);
        let a = argv(Launch::Command, &s, &manifest(), "say {model}; rm -rf /", 3).unwrap();
        assert_eq!(
            a,
            [
                "/usr/bin/dash",
                "-c",
                "echo",
                "say {model}; rm -rf /",
                "/run/prompt/episode-3.md",
                "m",
                "3",
                "agent-1"
            ]
        );
        let embedded = settings(&[
            ("OPENSWARM_CLIENT", "command"),
            ("OPENSWARM_COMMAND_ROW", "sh"),
            ("OPENSWARM_COMMAND", r#"["/usr/bin/dash","-c","codex exec {prompt}"]"#),
        ]);
        assert!(argv(Launch::Command, &embedded, &manifest(), "p", 1)
            .unwrap_err()
            .contains("embeds a placeholder"));
        let wrong_exe = settings(&[
            ("OPENSWARM_CLIENT", "command"),
            ("OPENSWARM_COMMAND_ROW", "sh"),
            ("OPENSWARM_COMMAND", r#"["/usr/local/bin/swarm","{prompt}"]"#),
        ]);
        assert!(argv(Launch::Command, &wrong_exe, &manifest(), "p", 1)
            .unwrap_err()
            .contains("not the command_row's"));
        let no_row = settings(&[
            ("OPENSWARM_CLIENT", "command"),
            ("OPENSWARM_COMMAND_ROW", "python"),
            ("OPENSWARM_COMMAND", r#"["/usr/bin/python3","{prompt}"]"#),
        ]);
        assert!(argv(Launch::Command, &no_row, &manifest(), "p", 1)
            .unwrap_err()
            .contains("no launch-manifest row"));
    }
}
