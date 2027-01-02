//! Read-only inspection: collecting a report never resolves or exports a source.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::export;
use crate::lock::Lock;
use crate::manifest::{self, Origin, Os};
use crate::paths::{self, Paths, display_dir};
use crate::profile::Active;
use crate::sync;

/// Selection fields in both skill and plugin inspection reports.
#[derive(Default, Serialize)]
pub struct Selection {
    profiles: Vec<String>,
    active_profiles: Vec<String>,
    profile_source: String,
    os: Vec<Os>,
    pub enabled: bool,
    exclusions: Vec<String>,
}

impl Selection {
    pub fn new<A>(active: &Active, targets: Option<&manifest::Targets<A>>) -> Self {
        let (profiles, os) = targets
            .map(|t| (t.profiles.clone(), t.os.clone()))
            .unwrap_or_default();
        let mut exclusions = Vec::new();
        if !manifest::matches_os(&os) {
            exclusions.push(format!(
                "OS {} is outside [{}]",
                std::env::consts::OS,
                manifest::join_os(&os)
            ));
        }
        if !active.includes(&profiles) {
            exclusions.push(format!(
                "active profiles do not match [{}]",
                profiles.join(", ")
            ));
        }
        Self {
            profiles,
            active_profiles: active.names.clone(),
            profile_source: active.from.to_string(),
            os,
            enabled: targets.is_some_and(|t| t.enabled(active)),
            exclusions,
        }
    }

    pub fn print(&self, unmanaged: bool) {
        let or_default = |s: String, empty: &str| if s.is_empty() { empty.into() } else { s };
        println!(
            "Profiles: {}\nActive profiles: {} ({})\nOS: {} (current: {})",
            or_default(self.profiles.join(", "), "all"),
            or_default(self.active_profiles.join(", "), "none"),
            self.profile_source,
            or_default(manifest::join_os(&self.os), "all"),
            std::env::consts::OS
        );
        println!(
            "Selection: {}",
            if unmanaged {
                "not in manifest".into()
            } else if self.enabled {
                "included".into()
            } else {
                format!("excluded: {}", self.exclusions.join("; "))
            }
        );
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginKind {
    #[default]
    Unmanaged,
    Git,
    Local,
    Command,
    App,
}

impl fmt::Display for OriginKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unmanaged => "unmanaged",
            Self::Git => "git",
            Self::Local => "local",
            Self::Command => "command",
            Self::App => "app",
        })
    }
}

#[derive(Default, Serialize)]
pub struct Report {
    pub name: String,
    pub manifest: PathBuf,
    pub origin: OriginKind,
    pub source: Option<String>,
    pub git_ref: Option<String>,
    pub subdir: Option<String>,
    #[serde(skip)]
    pub scope: Option<String>,
    pub locked: Option<crate::lock::LockedSkill>,
    pub lock_matches: bool,
    pub command: Option<crate::lock::CommandSkill>,
    pub content_path: Option<PathBuf>,
    pub content_available: bool,
    #[serde(flatten)]
    pub selection: Selection,
    pub agents: Vec<String>,
    pub links: Vec<Link>,
}

#[derive(Serialize)]
pub struct Link {
    pub path: PathBuf,
    pub target: Option<PathBuf>,
    pub recorded_target: Option<PathBuf>,
    pub owned: bool,
    pub status: LinkStatus,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkStatus {
    Missing,
    Unmanaged,
    Broken,
    DifferentTarget,
    Installed,
    LocalSource,
}

impl fmt::Display for LinkStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Missing => "missing",
            Self::Unmanaged => "unmanaged",
            Self::Broken => "broken (owned)",
            Self::DifferentTarget => "different target (owned)",
            Self::Installed => "installed (owned)",
            Self::LocalSource => "local source (direct)",
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UnmanagedKind {
    Symlink,
    Directory,
    File,
}

#[derive(Serialize)]
pub struct UnmanagedEntry {
    pub agent: String,
    pub name: String,
    pub path: PathBuf,
    pub kind: UnmanagedKind,
    pub target: Option<PathBuf>,
}

pub fn collect_unmanaged(
    manifest: &manifest::Manifest,
    owned: &BTreeMap<PathBuf, PathBuf>,
) -> Vec<UnmanagedEntry> {
    let mut seen = BTreeSet::new();
    let mut unmanaged = Vec::new();
    for agent in manifest.all_agents() {
        if !seen.insert(agent.dir.clone()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&agent.dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            let name = paths::file_name(&path);
            if name.starts_with('.') {
                continue;
            }
            let target = fs::read_link(&path).ok();
            if target.is_some() && owned.get(&path) == target.as_ref() {
                continue;
            }
            let kind = if target.is_some() {
                UnmanagedKind::Symlink
            } else if path.is_dir() {
                UnmanagedKind::Directory
            } else {
                UnmanagedKind::File
            };
            unmanaged.push(UnmanagedEntry {
                agent: agent.id.clone(),
                name,
                path,
                kind,
                target,
            });
        }
    }
    unmanaged
}

fn has_skill(path: &Path, local_source: bool) -> bool {
    if local_source {
        path.join("SKILL.md").is_file()
    } else {
        fs::symlink_metadata(path.join("SKILL.md")).is_ok_and(|m| m.is_file())
    }
}

fn inspect(
    path: PathBuf,
    records: &BTreeMap<PathBuf, PathBuf>,
    expected: Option<&Path>,
    local_source: bool,
) -> Result<Link> {
    let metadata = match fs::symlink_metadata(&path) {
        Ok(meta) => Some(meta),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err).with_context(|| format!("checking {}", path.display())),
    };
    let target = metadata
        .as_ref()
        .filter(|m| m.file_type().is_symlink())
        .map(|_| fs::read_link(&path))
        .transpose()?;
    let recorded_target = records.get(&path).cloned();
    let owned = target.is_some() && target == recorded_target;
    let status = if metadata.is_none() {
        LinkStatus::Missing
    } else if local_source && expected == Some(path.as_path()) {
        LinkStatus::LocalSource
    } else if !owned {
        LinkStatus::Unmanaged
    } else if !has_skill(&path, local_source) {
        LinkStatus::Broken
    } else if expected.is_some_and(|e| target.as_deref() != Some(e)) {
        LinkStatus::DifferentTarget
    } else {
        LinkStatus::Installed
    };
    Ok(Link {
        path,
        target,
        recorded_target,
        owned,
        status,
    })
}

pub fn run(paths: &Paths, active: &Active, name: &str, json: bool) -> Result<bool> {
    let manifest = if paths.manifest().try_exists()? {
        manifest::load(paths)?
    } else {
        manifest::parse("", paths)?
    };
    let data = if let Some(plugin) = manifest.plugins.iter().find(|p| p.name == name) {
        let lock = Lock::load(&paths.lock())?;
        let state = crate::plugins::State::load(paths)?;
        let report = crate::plugins::report(paths, active, plugin, &lock, &state)?;
        if !json {
            report.print(paths);
            return Ok(true);
        }
        crate::json::plugin_value(report)?
    } else {
        manifest::validate_name(name)?;
        let loaded = manifest::Loaded::expand(paths, manifest)?;
        let report = collect_loaded(paths, active, name, &loaded, &sync::owned_links(paths)?)?;
        if !json {
            report.print(paths);
            return Ok(true);
        }
        crate::json::report_value(report)?
    };
    crate::json::emit("info", "ok", data, serde_json::json!([]))?;
    Ok(true)
}

pub(crate) fn collect_loaded(
    paths: &Paths,
    active: &Active,
    name: &str,
    loaded: &manifest::Loaded,
    records: &BTreeMap<PathBuf, PathBuf>,
) -> Result<Report> {
    let manifest::Loaded { manifest, lock } = loaded;
    let skill = manifest.skills.iter().find(|s| s.name == name);
    let mut report = Report {
        name: name.into(),
        manifest: paths.manifest(),
        selection: Selection::new(active, skill.map(|s| &s.targets)),
        ..Report::default()
    };
    let mut destinations = BTreeSet::new();
    if let Some(skill) = skill {
        populate_origin(paths, lock, skill, &mut report)?;
        destinations.extend(skill.targets.agents.iter().map(|a| a.dir.join(name)));
    }
    for agent in manifest.all_agents() {
        let path = agent.dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                destinations.insert(path);
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("checking {}", paths.tilde(&path)));
            }
        }
    }
    destinations.extend(
        records
            .keys()
            .filter(|p| p.file_name().is_some_and(|n| n == name))
            .cloned(),
    );
    let is_local = report.origin == OriginKind::Local;
    for path in destinations {
        report.links.push(inspect(
            path,
            records,
            report.content_path.as_deref(),
            is_local,
        )?);
    }
    if report.origin == OriginKind::Unmanaged && report.links.is_empty() {
        bail!(
            "unknown skill `{name}`: not configured or found in configured agent directories (wildcard source names require a prior sync)"
        );
    }
    report.content_available = report
        .content_path
        .as_ref()
        .is_some_and(|p| has_skill(p, is_local));
    Ok(report)
}

fn populate_origin(
    paths: &Paths,
    lock: &Lock,
    skill: &manifest::Skill,
    report: &mut Report,
) -> Result<()> {
    let name = &skill.name;
    report.agents = skill.targets.agents.iter().map(|a| a.id.clone()).collect();
    match &skill.origin {
        Origin::App(_) => {
            report.origin = OriginKind::App;
            report.command = export::member(lock, name).cloned();
            report.source = report
                .command
                .as_ref()
                .and_then(|e| e.repository.clone())
                .or_else(|| skill.group.clone());
            report.content_path = report
                .command
                .as_ref()
                .map(|e| export::stored(paths, name, e));
        }
        Origin::Local(dir) | Origin::OptionalLocal(dir) => {
            report.origin = OriginKind::Local;
            report.content_path = Some(dir.clone());
        }
        Origin::Command(origin) => {
            report.origin = OriginKind::Command;
            report.command = lock.commands.get(name).cloned();
            if let Some(entry) = &report.command {
                report.lock_matches = entry.producer == *origin;
                report.content_path = Some(crate::app::skill_dir(paths, name, entry));
            }
        }
        Origin::Git(origin) => {
            report.origin = OriginKind::Git;
            report.source = Some(origin.repo.source.clone());
            report.git_ref = origin.repo.git_ref.clone();
            report.subdir = origin.subdir.clone();
            report.scope = origin.scope.clone();
            report.locked = lock.skills.get(name).cloned();
            if let Some(entry) = &report.locked {
                report.lock_matches = entry.matches(origin);
                let url = manifest::source_url(&entry.source)?;
                report.content_path = Some(paths.store_dir(&url, &entry.commit, &entry.subdir));
            }
        }
    }
    Ok(())
}

impl Report {
    pub fn print(&self, paths: &Paths) {
        println!(
            "Skill: {}\nOrigin: {}\nManifest: {}",
            self.name,
            self.origin,
            paths.tilde(&self.manifest)
        );
        if let Some(source) = &self.source {
            println!("Source: {source}");
        }
        if self.origin == OriginKind::Git {
            let subdir = match (&self.subdir, &self.scope) {
                (Some(subdir), _) => subdir.clone(),
                (None, Some(scope)) => format!("auto-discover under {scope}"),
                (None, None) => "auto-discover".into(),
            };
            println!(
                "Ref: {}\nSubdirectory: {subdir}",
                self.git_ref.as_deref().unwrap_or("default branch"),
            );
            if let Some(entry) = &self.locked {
                println!(
                    "Pinned commit: {}\nPinned source: {}\nPinned ref: {}\nPinned subdirectory: {}\nLock: {}",
                    entry.commit,
                    entry.source,
                    entry.git_ref.as_deref().unwrap_or("default branch"),
                    display_dir(&entry.subdir),
                    if self.lock_matches {
                        "matches manifest"
                    } else {
                        "stale (does not match manifest)"
                    }
                );
            } else {
                println!("Lock: not locked");
            }
        }
        if let Some(entry) = &self.command {
            println!(
                "App version: {}\nContent digest: {}",
                entry.snapshot.version.replace('\n', " / "),
                entry.snapshot.digest
            );
        }
        if self.origin == OriginKind::App && self.command.is_none() {
            println!("App export: not exported");
        }
        if let Some(path) = &self.content_path {
            println!(
                "Content: {} ({})",
                paths.tilde(path),
                if self.content_available {
                    "available"
                } else {
                    "missing SKILL.md"
                }
            );
        }
        println!("Agents: {}", self.agents.join(", "));
        self.selection.print(self.origin == OriginKind::Unmanaged);
        for link in &self.links {
            println!("Link: {} — {}", paths.tilde(&link.path), link.status);
            if let Some(target) = &link.target {
                println!("  Target: {}", paths.tilde(target));
            }
            if let Some(target) = &link.recorded_target {
                println!("  Recorded target: {}", paths.tilde(target));
            }
        }
    }
}
