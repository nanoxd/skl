//! Read-only inspection: collecting a report never resolves or exports a source.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::{
    export, git,
    lock::Lock,
    manifest::{self, Origin},
    paths::Paths,
    profile::Active,
    sync,
};

/// Selection fields in both skill and plugin inspection reports.
#[derive(Serialize)]
pub struct Selection {
    profiles: Vec<String>,
    active_profiles: Vec<String>,
    profile_source: String,
    os: Vec<String>,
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
                os.join(", ")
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
        println!(
            "Profiles: {}\nActive profiles: {} ({})\nOS: {} (current: {})",
            if self.profiles.is_empty() {
                "all".into()
            } else {
                self.profiles.join(", ")
            },
            if self.active_profiles.is_empty() {
                "none".into()
            } else {
                self.active_profiles.join(", ")
            },
            self.profile_source,
            if self.os.is_empty() {
                "all".into()
            } else {
                self.os.join(", ")
            },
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

#[derive(Serialize)]
pub struct Report {
    pub name: String,
    pub manifest: PathBuf,
    pub origin: String,
    /// A Git skill's source, or the declared source an app member came from.
    pub source: Option<String>,
    pub git_ref: Option<String>,
    pub subdir: Option<String>,
    /// The declared source's `subdir` that name lookups stay beneath.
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

impl std::fmt::Display for LinkStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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

/// The report for a plugin entry, which `info` shows before any skill of that name,
/// as `update` and `remove` also take a plugin name first.
pub fn plugin(
    paths: &Paths,
    active: &Active,
    name: &str,
) -> Result<Option<crate::plugins::Report>> {
    if !paths.manifest().try_exists()? {
        return Ok(None);
    }
    let manifest = manifest::load(paths)?;
    let Some(plugin) = manifest.plugins.iter().find(|p| p.name == name) else {
        return Ok(None);
    };
    let lock = Lock::load(&paths.lock())?;
    let state = crate::plugins::State::load(paths)?;
    crate::plugins::report(paths, active, plugin, &lock, &state).map(Some)
}

pub fn collect(paths: &Paths, active: &Active, name: &str) -> Result<Report> {
    manifest::validate_name(name)?;
    let mut manifest = if paths.manifest().try_exists()? {
        manifest::load(paths)?
    } else {
        manifest::parse("", paths)?
    };
    let lock = Lock::load(&paths.lock())?;
    crate::repositories::append(paths, &mut manifest, &lock.repositories)?;
    let explicit = manifest.skills.iter().any(|s| s.name == name);
    export::append(paths, &mut manifest, &lock.commands, &Default::default())?;
    let records = sync::owned_links(paths)?;
    collect_loaded(paths, active, name, &manifest, &lock, &records, explicit)
}

pub(crate) fn collect_loaded(
    paths: &Paths,
    active: &Active,
    name: &str,
    manifest: &manifest::Manifest,
    lock: &Lock,
    records: &BTreeMap<PathBuf, PathBuf>,
    explicit: bool,
) -> Result<Report> {
    let skill = manifest.skills.iter().find(|s| s.name == name);
    let mut report = Report {
        name: name.into(),
        manifest: paths.manifest(),
        origin: "unmanaged".into(),
        source: None,
        git_ref: None,
        subdir: None,
        scope: None,
        locked: None,
        lock_matches: false,
        command: None,
        content_path: None,
        content_available: false,
        selection: Selection::new(active, skill.map(|s| &s.targets)),
        agents: vec![],
        links: vec![],
    };
    let mut destinations = BTreeSet::new();
    if let Some(skill) = skill {
        report.agents = skill.targets.agents.iter().map(|a| a.id.clone()).collect();
        destinations.extend(skill.targets.agents.iter().map(|a| a.dir.join(name)));
        if !explicit {
            report.origin = "app".into();
            report.command = export::member(lock, name).cloned();
            // The lock knows the exporting source; otherwise use the selection.
            report.source = report
                .command
                .as_ref()
                .and_then(|e| e.repository.clone())
                .or_else(|| {
                    let mut apps = manifest.apps.iter();
                    apps.find(|(_, app)| app.selects(name))
                        .map(|(alias, _)| alias.clone())
                });
            report.content_path = report
                .command
                .as_ref()
                .map(|e| export::stored(paths, name, e));
        } else {
            match &skill.origin {
                Origin::Local(dir) | Origin::OptionalLocal(dir) => {
                    report.origin = "local".into();
                    report.content_path = Some(dir.clone());
                }
                Origin::Command(origin) => {
                    report.origin = "command".into();
                    report.command = lock.commands.get(name).cloned();
                    if let Some(entry) = lock.commands.get(name) {
                        report.lock_matches = entry.producer == *origin;
                        report.content_path = Some(crate::app::skill_dir(paths, name, entry));
                    }
                }
                Origin::Git(origin) => {
                    report.origin = "git".into();
                    report.source = Some(origin.repo.source.clone());
                    report.git_ref = origin.repo.git_ref.clone();
                    report.subdir = origin.subdir.clone();
                    report.scope = origin.scope.clone();
                    report.locked = lock.skills.get(name).cloned();
                    if let Some(entry) = &report.locked {
                        report.lock_matches = entry.matches(origin);
                        let url = manifest::source_url(&entry.source)?;
                        report.content_path = Some(
                            paths
                                .store()
                                .join(git::cache_key(&url))
                                .join(&entry.commit)
                                .join(sync::store_name(&entry.subdir)),
                        );
                    }
                }
            }
        }
    }
    // Include existing copies in every configured destination, and old recorded links
    // after an agent override changes. A state record alone never proves ownership.
    for agent in manifest
        .agents
        .iter()
        .chain(manifest.skills.iter().flat_map(|s| &s.targets.agents))
    {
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
    for path in destinations {
        report.links.push(inspect(
            path,
            records,
            report.content_path.as_deref(),
            report.origin == "local",
        )?);
    }
    if report.origin == "unmanaged" && report.links.is_empty() {
        bail!(
            "unknown skill `{name}`: not configured or found in configured agent directories (wildcard source names require a prior sync)"
        );
    }
    report.content_available = report
        .content_path
        .as_ref()
        .is_some_and(|p| has_skill(p, report.origin == "local"));
    Ok(report)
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
        if self.origin == "git" {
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
                    if entry.subdir.is_empty() {
                        "."
                    } else {
                        &entry.subdir
                    },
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
        if self.origin == "app" && self.command.is_none() {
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
        self.selection.print(self.origin == "unmanaged");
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
