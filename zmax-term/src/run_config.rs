//! Named run configurations (JetBrains-style "Run/Debug Configurations").
//!
//! Each config is a name + shell command + working directory (+ optional env).
//! The list and the active selection persist to `<workspace>/.zmax/run-configs.toml`
//! ("store as project file"). The Run toolbar / keybinding runs the active config;
//! the manager TUI (`ui::run_config::RunConfigPanel`) does CRUD over the list.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RunConfig {
    pub name: String,
    /// Full shell command line, e.g. `cargo run --release` or `npm run dev`.
    pub command: String,
    /// Working directory. Empty = workspace root; relative is resolved against it.
    pub dir: String,
    /// Newline-separated `KEY=VALUE` environment overrides.
    pub env: String,
    /// JetBrains "Before launch" build-tool tasks: shell commands run, in
    /// order, before `command`, each in its own directory. The run stops at
    /// the first that fails.
    pub before: Vec<BeforeTask>,
    /// The Services view folder the configuration is grouped in; empty for
    /// none (JetBrains "Group Configurations").
    pub folder: String,
    /// Hidden from the Services view (JetBrains "Hide Configuration").
    pub hidden: bool,
    /// The run target (`run_targets`) the command executes on; empty runs it
    /// here (JetBrains "Run on").
    pub target: String,
    /// Made by running a file rather than saved (a JetBrains temporary
    /// configuration): only the [`TEMPORARY_LIMIT`] most recently run ones
    /// are kept, until "Save Configuration" makes it permanent.
    pub temporary: bool,
}

/// A build-tool task run before a configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BeforeTask {
    pub dir: String,
    pub command: String,
}

impl RunConfig {
    /// The command line a run of this configuration executes: the before
    /// tasks, each in its directory, then the configured command.
    pub fn command_line(&self) -> String {
        let env_prefix: String = self
            .env
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && l.contains('='))
            .map(|l| format!("{l} "))
            .collect();
        let mut steps: Vec<String> = self
            .before
            .iter()
            .map(|t| format!("(cd '{}' && {})", t.dir.replace('\'', "'\\''"), t.command))
            .collect();
        steps.push(format!("{env_prefix}{}", self.command));
        let line = steps.join(" && ");
        match (!self.target.is_empty())
            .then(|| crate::run_targets::find(&self.target))
            .flatten()
        {
            Some(target) => target.wrap(
                &zmax_loader::find_workspace().0,
                &resolve_dir(&self.dir),
                &line,
            ),
            None => line,
        }
    }
}

/// JetBrains "Execute Before Run/Debug" (`ExternalSystem.BeforeRun`): add a
/// build-tool task to the active configuration's before-launch steps.
/// Returns the configuration's name, or `None` with no active configuration.
pub fn add_before_task(dir: &std::path::Path, command: &str) -> Option<String> {
    let mut data = load();
    let config = data.configs.get_mut(data.active)?;
    let task = BeforeTask {
        dir: dir.to_string_lossy().into_owned(),
        command: command.to_string(),
    };
    if !config.before.contains(&task) {
        config.before.push(task);
    }
    let name = config.name.clone();
    save(&data);
    Some(name)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RunConfigs {
    /// Index of the active config in `configs`.
    pub active: usize,
    #[serde(rename = "config", default)]
    pub configs: Vec<RunConfig>,
    /// Configuration types removed from the Services view (JetBrains "Remove
    /// Type"): the programs their commands run.
    pub removed_types: Vec<String>,
    /// The names of the temporary configurations, most recently run first.
    pub recent_temporaries: Vec<String>,
}

/// How many temporary configurations are kept: the default of JetBrains'
/// `temporary.configurations.limit` advanced setting.
pub const TEMPORARY_LIMIT: usize = 5;

/// URL-safe base64 (no padding), dependency-free — for encoding a workspace path
/// into a single filesystem-safe directory component.
fn b64_url(input: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b1 = chunk[0] as u32;
        let b2 = *chunk.get(1).unwrap_or(&0) as u32;
        let b3 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b1 << 16) | (b2 << 8) | b3;
        out.push(A[((n >> 18) & 63) as usize] as char);
        out.push(A[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(A[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(A[(n & 63) as usize] as char);
        }
    }
    out
}

/// Decode a [`b64_url`] string back to bytes. `None` on a character outside the
/// alphabet or a truncated group — a stray directory under `projects/` should be
/// skipped, not guessed at.
fn b64_url_decode(input: &str) -> Option<Vec<u8>> {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bits = 0u32;
    let mut nbits = 0u32;
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    for c in input.bytes() {
        let v = A.iter().position(|&a| a == c)? as u32;
        bits = (bits << 6) | v;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((bits >> nbits) as u8);
        }
    }
    Some(out)
}

/// The projects zmax has state for, newest first: the roots encoded in the
/// `projects/<name>-<b64(path)>` directory names, ordered by the state
/// directory's mtime. A root that no longer exists on disk is dropped — the
/// state directory outlives a deleted checkout.
pub fn recent_projects() -> Vec<PathBuf> {
    let mut rows: Vec<(std::time::SystemTime, PathBuf)> =
        std::fs::read_dir(zmax_loader::config_dir().join("projects"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let (_, key) = name.rsplit_once('-')?;
                let path = PathBuf::from(String::from_utf8(b64_url_decode(key)?).ok()?);
                if !path.is_dir() {
                    return None;
                }
                let when = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                Some((when, path))
            })
            .collect();
    rows.sort_by_key(|a| std::cmp::Reverse(a.0));
    rows.into_iter().map(|(_, path)| path).collect()
}

/// The per-project state directory under the global config dir — where all
/// project-specific files live so the project tree isn't polluted with a
/// `.zmax/`. Named `<project>-<base64(full path)>` so it's readable AND unique
/// (same-named projects never collide): `~/.zmax/projects/<project>-<b64>/`.
pub fn project_dir() -> PathBuf {
    let root = zmax_loader::find_workspace().0;
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "global".to_string());
    let key = b64_url(root.to_string_lossy().as_bytes());
    zmax_loader::config_dir()
        .join("projects")
        .join(format!("{name}-{key}"))
}

fn store_path() -> PathBuf {
    project_dir().join("run-configs.toml")
}

pub fn load() -> RunConfigs {
    std::fs::read_to_string(store_path())
        .ok()
        .and_then(|c| toml::from_str(&c).ok())
        .unwrap_or_default()
}

pub fn save(data: &RunConfigs) {
    let Ok(contents) = toml::to_string_pretty(data) else {
        return;
    };
    let path = store_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, contents);
}

impl RunConfigs {
    /// Remove config `index`, keeping `active` on the config it pointed at, or
    /// on the nearest one left when that config is the one removed.
    pub fn remove(&mut self, index: usize) -> Option<RunConfig> {
        if index >= self.configs.len() {
            return None;
        }
        let removed = self.configs.remove(index);
        if self.active > index || self.active >= self.configs.len() {
            self.active = self.active.saturating_sub(1);
        }
        Some(removed)
    }

    /// Create (or update) the configuration `name`, make it the active one and
    /// return it. A new one is temporary; running a temporary one moves it to
    /// the front of the recently run temporaries, and those past
    /// [`TEMPORARY_LIMIT`] are removed (JetBrains `refreshUsagesList`,
    /// `trimUsageListToLimit`, `checkRecentsLimit`).
    pub fn upsert(&mut self, name: String, command: String, dir: String) -> RunConfig {
        if let Some(i) = self.configs.iter().position(|c| c.name == name) {
            self.configs[i].command = command;
            self.configs[i].dir = dir;
            self.active = i;
        } else {
            self.configs.push(RunConfig {
                name: name.clone(),
                command,
                dir,
                temporary: true,
                ..Default::default()
            });
            self.active = self.configs.len() - 1;
        }
        if self.configs[self.active].temporary {
            // Names a rename or a removal left behind go; a temporary made some
            // other way (a copy, a rename) counts as the least recently run.
            let configs = &self.configs;
            self.recent_temporaries
                .retain(|n| *n != name && configs.iter().any(|c| c.temporary && c.name == *n));
            for c in configs {
                if c.temporary && c.name != name && !self.recent_temporaries.contains(&c.name) {
                    self.recent_temporaries.push(c.name.clone());
                }
            }
            self.recent_temporaries.insert(0, name.clone());
            self.recent_temporaries.truncate(TEMPORARY_LIMIT);
            while let Some(i) = self
                .configs
                .iter()
                .position(|c| c.temporary && !self.recent_temporaries.contains(&c.name))
            {
                self.remove(i);
            }
        }
        self.configs[self.active].clone()
    }

    /// JetBrains "Save Configuration" (`SaveTemporaryRunConfiguration`,
    /// `RunManager.makeStable`): make the active temporary configuration
    /// permanent. Returns its name, or why it cannot.
    pub fn make_stable(&mut self) -> Result<String, String> {
        let config = self
            .configs
            .get_mut(self.active)
            .ok_or("no run configurations")?;
        if !config.temporary {
            return Err(format!(
                "run configuration '{}' is not temporary",
                config.name
            ));
        }
        config.temporary = false;
        let name = config.name.clone();
        self.recent_temporaries.retain(|n| *n != name);
        Ok(name)
    }
}

/// The currently-selected config, if the list is non-empty.
pub fn active() -> Option<RunConfig> {
    let data = load();
    data.configs.get(data.active).cloned()
}

/// [`RunConfigs::upsert`] on the stored configurations, saved. The JetBrains
/// "right-click → Run" flow: running a file materializes a temporary
/// configuration rather than a one-shot command.
pub fn upsert_active(name: String, command: String, dir: String) -> RunConfig {
    let mut data = load();
    let cfg = data.upsert(name, command, dir);
    save(&data);
    cfg
}

/// Resolve a config's `dir` field to an absolute working directory.
pub fn resolve_dir(dir: &str) -> PathBuf {
    let root = zmax_loader::find_workspace().0;
    if dir.trim().is_empty() {
        root
    } else {
        let p = PathBuf::from(dir);
        if p.is_absolute() {
            p
        } else {
            root.join(p)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{b64_url, b64_url_decode};

    #[test]
    fn the_project_key_round_trips() {
        for path in ["/Users/someone/code/zmax", "/tmp/a", "/x/caf\u{e9}", "/"] {
            let key = b64_url(path.as_bytes());
            assert_eq!(
                b64_url_decode(&key).and_then(|b| String::from_utf8(b).ok()),
                Some(path.to_string()),
                "key {key} did not decode back to {path}"
            );
        }
    }

    #[test]
    fn a_key_with_a_foreign_character_decodes_to_nothing() {
        assert!(b64_url_decode("abc*def").is_none());
    }

    #[test]
    fn removing_a_config_keeps_active_on_the_same_one() {
        let named = |names: &[&str]| super::RunConfigs {
            active: 0,
            configs: names
                .iter()
                .map(|n| super::RunConfig {
                    name: n.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let mut data = named(&["a", "b", "c"]);
        data.active = 2;
        data.remove(0);
        assert_eq!("c", data.configs[data.active].name);

        let mut data = named(&["a", "b"]);
        data.active = 1;
        data.remove(1);
        assert_eq!(
            0, data.active,
            "the removed active one falls back to its neighbour"
        );
        assert!(data.remove(5).is_none());
    }

    #[test]
    fn run_files_are_temporary_and_only_the_most_recently_run_are_kept() {
        let mut data = super::RunConfigs::default();
        let names = |data: &super::RunConfigs| -> Vec<String> {
            data.configs.iter().map(|c| c.name.clone()).collect()
        };
        let run = |data: &mut super::RunConfigs, name: &str| {
            data.upsert(name.into(), format!("run {name}"), String::new())
        };
        data.configs.push(super::RunConfig {
            name: "saved".into(),
            ..Default::default()
        });
        assert!(run(&mut data, "a").temporary);
        assert!(data.make_stable().is_ok());
        assert!(!data.configs[data.active].temporary);
        assert!(data.recent_temporaries.is_empty());
        assert!(data.make_stable().unwrap_err().contains("not temporary"));
        for name in ["b", "c", "d", "e", "f"] {
            run(&mut data, name);
        }
        // Running b again makes c the least recently run of six temporaries.
        run(&mut data, "b");
        run(&mut data, "g");
        assert_eq!(names(&data), ["saved", "a", "b", "d", "e", "f", "g"]);
        assert_eq!(data.recent_temporaries, ["g", "b", "f", "e", "d"]);
        assert_eq!(data.configs[data.active].name, "g");
        assert_eq!(data.configs[data.active].command, "run g");

        // A copy of a temporary counts as the least recently run, and a
        // removed one stops taking a place.
        let copy = super::RunConfig {
            name: "f copy".into(),
            ..data.configs[5].clone()
        };
        data.configs.push(copy);
        let d = data.configs.iter().position(|c| c.name == "d").unwrap();
        data.remove(d);
        run(&mut data, "h");
        assert_eq!(data.recent_temporaries, ["h", "g", "b", "f", "e"]);
        assert_eq!(names(&data), ["saved", "a", "b", "e", "f", "g", "h"]);
        assert_eq!(data.configs[data.active].name, "h");

        // Under the limit a copy is kept, behind the ones run since.
        let copy = super::RunConfig {
            name: "h copy".into(),
            ..data.configs[6].clone()
        };
        data.configs.push(copy);
        for gone in ["b", "e"] {
            let i = data.configs.iter().position(|c| c.name == gone).unwrap();
            data.remove(i);
        }
        run(&mut data, "g");
        assert_eq!(data.recent_temporaries, ["g", "h", "f", "h copy"]);
        assert_eq!(names(&data), ["saved", "a", "f", "g", "h", "h copy"]);
    }

    #[test]
    fn before_tasks_run_first_in_their_directories() {
        let config = super::RunConfig {
            command: "cargo run".into(),
            env: "RUST_LOG=debug".into(),
            before: vec![super::BeforeTask {
                dir: "/w/tool".into(),
                command: "cargo fmt".into(),
            }],
            ..Default::default()
        };
        assert_eq!(
            "(cd '/w/tool' && cargo fmt) && RUST_LOG=debug cargo run",
            config.command_line()
        );
    }
}
