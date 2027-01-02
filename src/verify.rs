//! Opt-in, offline verification of cached skill contents. No installation writes.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::doctor::Diagnostic;
use crate::export;
use crate::git::Git;
use crate::lock::Lock;
use crate::manifest::{self, Origin};
use crate::paths::{Paths, is_valid_subdir};
use crate::plugins::Harness;
use crate::profile::Active;
use crate::repositories;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum SourceKind {
    Git,
    Command,
    App,
    Local,
    Plugin,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Verified,
    Drift,
    Unavailable,
    Skipped,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Verified => "verified",
            Self::Drift => "drift",
            Self::Unavailable => "unavailable",
            Self::Skipped => "skipped",
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum ChangeKind {
    Added,
    Deleted,
    Changed,
    DigestChanged,
}

impl fmt::Display for ChangeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Added => "added",
            Self::Deleted => "deleted",
            Self::Changed => "changed",
            Self::DigestChanged => "digest-changed",
        })
    }
}

#[derive(Serialize)]
struct Observation {
    name: String,
    source_kind: SourceKind,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    agents: Vec<Harness>,
    status: Status,
    path: Option<PathBuf>,
    message: String,
    changes: Vec<Change>,
}

#[derive(Serialize)]
struct Change {
    path: PathBuf,
    kind: ChangeKind,
}

impl Observation {
    fn diagnostic(&self) -> Option<Diagnostic> {
        let code = match self.status {
            Status::Drift => "content-drift",
            Status::Unavailable => "baseline-unavailable",
            Status::Verified | Status::Skipped => return None,
        };
        let remedy = if self.source_kind == SourceKind::Plugin {
            "Inspect the reported content; restore the cache from a trusted copy or move the affected plugin directory aside and run skl sync. Verification never repairs files."
        } else {
            "Inspect the reported content; restore the cache from a trusted copy or move the affected skill directory aside and run skl sync. Verification never repairs files."
        };
        Some(Diagnostic::new(
            code,
            Some(&self.name),
            self.path.clone(),
            self.message.clone(),
            remedy,
        ))
    }

    fn record_result(&mut self, result: Result<Vec<Change>>, skip_on_err: bool) {
        match result {
            Ok(changes) if changes.is_empty() => {
                self.status = Status::Verified;
                self.message = "cached content matches the pinned baseline".into();
            }
            Ok(changes) => {
                self.status = Status::Drift;
                self.message = "cached content differs from the pinned baseline".into();
                self.changes = changes;
            }
            Err(error) => {
                self.status = if skip_on_err {
                    Status::Skipped
                } else {
                    Status::Unavailable
                };
                self.message = format!("{error:#}");
            }
        }
    }
}

pub fn run(paths: &Paths, active: &Active, names: &[String], json_output: bool) -> Result<bool> {
    let mut loaded = manifest::Loaded::open(paths)?;
    for name in names {
        manifest::validate_name(name)?;
        ensure!(
            loaded.manifest.skills.iter().any(|s| s.name == *name)
                || loaded.manifest.plugins.iter().any(|p| p.name == *name),
            "unknown skill or plugin `{name}`"
        );
    }
    let mut diagnostics = Vec::new();
    if names.is_empty() {
        for alias in repositories::pending(&loaded.manifest, &loaded.lock.repositories, active) {
            diagnostics.push(Diagnostic::new(
                "baseline-unavailable",
                None,
                Some(std::path::absolute(paths.lock())?),
                format!("source `{alias}` has missing or stale wildcard coverage"),
                "Run skl sync to populate the pinned baseline, then verify again.",
            ));
        }
    }
    let git = Git::new(paths.repos());
    let mut observations = Vec::new();
    loaded.manifest.skills.sort_by(|a, b| a.name.cmp(&b.name));
    for skill in &loaded.manifest.skills {
        if !names.is_empty() && !names.contains(&skill.name) {
            continue;
        }
        let obs = verify_skill(paths, active, &git, &loaded.lock, skill)?;
        diagnostics.extend(obs.diagnostic());
        observations.push(obs);
    }
    let state = crate::plugins::State::load(paths)?;
    loaded.manifest.plugins.sort_by(|a, b| a.name.cmp(&b.name));
    for plugin in &loaded.manifest.plugins {
        if !names.is_empty() && !names.contains(&plugin.name) {
            continue;
        }
        for obs in verify_plugin(paths, active, &git, &loaded.lock, &state, plugin)? {
            diagnostics.extend(obs.diagnostic());
            observations.push(obs);
        }
    }
    if json_output {
        return crate::json::health(
            "verify",
            json!({
                "skills": serde_json::to_value(observations)?,
                "active_profiles": active.names,
                "profile_source": active.from.to_string(),
            }),
            &diagnostics,
        );
    }
    print_observations(paths, observations, &diagnostics);
    Ok(diagnostics.is_empty())
}

fn verify_skill(
    paths: &Paths,
    active: &Active,
    git: &Git,
    lock: &Lock,
    skill: &manifest::Skill,
) -> Result<Observation> {
    let kind = match &skill.origin {
        Origin::Git(_) => SourceKind::Git,
        Origin::Command(_) => SourceKind::Command,
        Origin::App(_) => SourceKind::App,
        Origin::Local(_) | Origin::OptionalLocal(_) => SourceKind::Local,
    };
    let mut obs = Observation {
        name: skill.name.clone(),
        source_kind: kind,
        agents: Vec::new(),
        status: Status::Skipped,
        path: None,
        message: "disabled for the active profiles or operating system".into(),
        changes: Vec::new(),
    };
    if !skill.enabled(active) {
        return Ok(obs);
    }
    let verified = match &skill.origin {
        Origin::Command(origin) => (|| -> Result<Vec<Change>> {
            let entry = lock
                .commands
                .get(&skill.name)
                .filter(|e| e.producer == *origin)
                .context("no matching command snapshot")?;
            let target = crate::app::skill_dir(paths, &skill.name, entry);
            obs.path = Some(std::path::absolute(&target)?);
            ensure_directory_chain(&paths.store(), &target)?;
            ensure!(
                export::content_digest(&target)? == entry.snapshot.digest,
                "command snapshot digest mismatch"
            );
            Ok(Vec::new())
        })(),
        Origin::Git(origin) => (|| -> Result<Vec<Change>> {
            let entry = lock
                .skills
                .get(&skill.name)
                .filter(|entry| entry.matches(origin))
                .context("no matching locked Git baseline")?;
            ensure!(
                is_valid_subdir(&entry.subdir),
                "invalid locked skill directory"
            );
            let target = paths.store_dir(&origin.repo.url, &entry.commit, &entry.subdir);
            obs.path = Some(std::path::absolute(&target)?);
            let temporary = tempfile::tempdir()?;
            let baseline = temporary.path().join("baseline");
            git.export_cached(&origin.repo.url, &entry.commit, &entry.subdir, &baseline)
                .context("locked Git baseline is unavailable in the existing repository cache")?;
            let expected = tree(&baseline)?;
            ensure_directory_chain(&paths.store(), &target)?;
            Ok(compare(&expected, &tree(&target)?))
        })(),
        Origin::App(target) => (|| -> Result<Vec<Change>> {
            obs.path = Some(std::path::absolute(target)?);
            let entry =
                export::member(lock, &skill.name).context("no locked app snapshot digest")?;
            ensure_directory_chain(&paths.store(), target)?;
            Ok(
                if export::content_digest(target)? == entry.snapshot.digest {
                    Vec::new()
                } else {
                    vec![Change {
                        path: PathBuf::from("."),
                        kind: ChangeKind::DigestChanged,
                    }]
                },
            )
        })(),
        Origin::Local(_) | Origin::OptionalLocal(_) => Err(anyhow::anyhow!(
            "local skills have no pinned content baseline"
        )),
    };
    obs.record_result(verified, kind == SourceKind::Local);
    Ok(obs)
}

fn print_observations(paths: &Paths, observations: Vec<Observation>, diagnostics: &[Diagnostic]) {
    for obs in observations {
        let location = obs
            .path
            .as_ref()
            .map(|p| format!(" ({})", paths.tilde(p)))
            .unwrap_or_default();
        let agents = if obs.agents.is_empty() {
            String::new()
        } else {
            let names: Vec<_> = obs.agents.iter().map(|a| a.id()).collect();
            format!(" [{}]", names.join(", "))
        };
        println!(
            "{}: {}{agents}{location}: {}",
            obs.status, obs.name, obs.message
        );
        for change in obs.changes {
            println!("  {}: {}", change.kind, change.path.display());
        }
    }
    for diagnostic in diagnostics.iter().filter(|d| d.skill.is_none()) {
        println!("{}: {}", diagnostic.code, diagnostic.message);
    }
}

fn verify_plugin(
    paths: &Paths,
    active: &Active,
    git: &Git,
    lock: &Lock,
    state: &crate::plugins::State,
    plugin: &crate::plugins::Plugin,
) -> Result<Vec<Observation>> {
    let make = |agents: Vec<Harness>, status, path, message: String| Observation {
        name: plugin.name.clone(),
        source_kind: SourceKind::Plugin,
        agents,
        status,
        path,
        message,
        changes: Vec::new(),
    };
    if !plugin.enabled(active) {
        return Ok(vec![make(
            Vec::new(),
            Status::Skipped,
            None,
            "disabled for the active profiles or operating system".into(),
        )]);
    }
    let Some(entry) = lock.plugins.get(&plugin.name).filter(|e| e.matches(plugin)) else {
        return Ok(vec![make(
            Vec::new(),
            Status::Unavailable,
            None,
            "no matching locked Git baseline".into(),
        )]);
    };
    let mut folders: BTreeMap<&str, Vec<Harness>> = BTreeMap::new();
    for &harness in &plugin.targets.agents {
        if let Some(dir) = entry.subdirs.get(harness.id()) {
            folders.entry(dir).or_default().push(harness);
        }
    }
    let mut out = Vec::new();
    for (dir, agents) in folders {
        let target = paths.store_dir(&plugin.repo.url, &entry.commit, dir);
        let cursor_copy = agents
            .contains(&Harness::Cursor)
            .then(|| {
                state
                    .get(Harness::Cursor, &plugin.name)
                    .filter(|r| r.target == target)
                    .map(|r| crate::plugins::local_dir(paths).join(&r.id))
            })
            .flatten();
        let temporary = tempfile::tempdir()?;
        let baseline = temporary.path().join("baseline");
        let expected = git
            .export_cached(&plugin.repo.url, &entry.commit, dir, &baseline)
            .context("locked Git baseline is unavailable in the existing repository cache")
            .and_then(|()| tree(&baseline));
        let targets = std::iter::once((target, agents, true)).chain(
            cursor_copy
                .into_iter()
                .map(|c| (c, vec![Harness::Cursor], false)),
        );
        for (path, agents, in_store) in targets {
            let mut item = make(
                agents,
                Status::Verified,
                Some(std::path::absolute(&path)?),
                String::new(),
            );
            let result = expected
                .as_ref()
                .map_err(|e| anyhow::anyhow!("{e:#}"))
                .and_then(|expected| {
                    if in_store {
                        ensure_directory_chain(&paths.store(), &path)?;
                    } else {
                        ensure!(
                            fs::symlink_metadata(&path)?.is_dir(),
                            "{} is not a directory",
                            path.display()
                        );
                    }
                    Ok(compare(expected, &tree(&path)?))
                });
            item.record_result(result, false);
            out.push(item);
        }
    }
    Ok(out)
}

fn ensure_directory_chain(store: &Path, target: &Path) -> Result<()> {
    let relative = target.strip_prefix(store)?;
    let mut path = store.to_path_buf();
    ensure!(
        fs::symlink_metadata(&path)?.is_dir(),
        "cache directory is missing or is a symlink: {}",
        path.display()
    );
    for component in relative.components() {
        ensure!(
            matches!(component, Component::Normal(_)),
            "invalid cache directory"
        );
        path.push(component);
        ensure!(
            fs::symlink_metadata(&path)?.is_dir(),
            "cache directory is missing or is a symlink: {}",
            path.display()
        );
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum Node {
    Directory,
    File { digest: Vec<u8>, executable: u32 },
    Symlink(PathBuf),
    Unsupported,
}

fn tree(root: &Path) -> Result<BTreeMap<PathBuf, Node>> {
    fn visit(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Node>) -> Result<()> {
        for child in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let path = child?.path();
            let metadata = fs::symlink_metadata(&path)?;
            let node = if metadata.is_dir() {
                Node::Directory
            } else if metadata.file_type().is_symlink() {
                Node::Symlink(fs::read_link(&path)?)
            } else if metadata.is_file() {
                let mut file = fs::File::open(&path)?;
                let mut hash = Sha256::new();
                let mut buffer = [0; 64 * 1024];
                loop {
                    let read = file.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    if let Some(chunk) = buffer.get(..read) {
                        hash.update(chunk);
                    }
                }
                Node::File {
                    digest: hash.finalize().to_vec(),
                    executable: metadata.permissions().mode() & 0o111,
                }
            } else {
                Node::Unsupported
            };
            out.insert(path.strip_prefix(root)?.to_path_buf(), node);
            if metadata.is_dir() {
                visit(root, &path, out)?;
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    visit(root, root, &mut out)?;
    Ok(out)
}

fn compare(expected: &BTreeMap<PathBuf, Node>, actual: &BTreeMap<PathBuf, Node>) -> Vec<Change> {
    expected
        .keys()
        .chain(actual.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|path| {
            let kind = match (expected.get(path), actual.get(path)) {
                (None, Some(_)) => ChangeKind::Added,
                (Some(_), None) => ChangeKind::Deleted,
                (Some(left), Some(right)) if left != right => ChangeKind::Changed,
                _ => return None,
            };
            Some(Change {
                path: path.clone(),
                kind,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn non_utf8_change_paths_return_serialization_errors() {
        let change = Change {
            path: PathBuf::from(std::ffi::OsString::from_vec(b"invalid-\xff".to_vec())),
            kind: ChangeKind::Added,
        };
        assert!(serde_json::to_value(change).is_err());
    }
}
