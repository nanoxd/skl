//! Offline, read-only installation diagnostics. Collection is separate from output.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::lock::Lock;
use crate::manifest::{self, Manifest, Origin};
use crate::paths::Paths;
use crate::plugins::{Harness, InstallStatus};
use crate::profile::Active;
use crate::sync;

#[derive(Debug)]
pub struct Diagnostic {
    pub code: &'static str,
    pub skill: Option<String>,
    pub path: Option<PathBuf>,
    pub message: String,
    pub remedy: &'static str,
}

impl Diagnostic {
    pub fn missing_source(paths: &Paths, alias: &str) -> Self {
        Self::new(
            "source-not-locked",
            None,
            Some(paths.lock()),
            format!("source `{alias}` wildcard coverage is missing or stale"),
            "Run skl sync to discover the source's skills.",
        )
    }

    pub fn new(
        code: &'static str,
        skill: Option<&str>,
        path: Option<PathBuf>,
        message: impl Into<String>,
        remedy: &'static str,
    ) -> Self {
        Self {
            code,
            skill: skill.map(str::to_owned),
            path,
            message: message.into(),
            remedy,
        }
    }
}

pub fn run(paths: &Paths, active: &Active) -> Result<bool> {
    let diagnostics = collect(paths, active)?;
    for d in &diagnostics {
        let subject = d.skill.as_deref().unwrap_or("installation");
        let location = d
            .path
            .as_ref()
            .map(|p| format!(" ({})", paths.tilde(p)))
            .unwrap_or_default();
        println!("{}: {subject}{location}: {}", d.code, d.message);
        println!("  {}", d.remedy);
    }
    if diagnostics.is_empty() {
        println!("No problems found for the active profiles and operating system.");
    } else {
        println!(
            "{} problem(s) found. No files were changed.",
            diagnostics.len()
        );
    }
    Ok(diagnostics.is_empty())
}

pub fn collect(paths: &Paths, active: &Active) -> Result<Vec<Diagnostic>> {
    let mut manifest = manifest::load(paths)
        .context("check skills.toml and fix its configuration before running doctor again")?;
    let lock = Lock::load(&paths.lock()).context(
        "check skills.lock; restore a valid lockfile from dotfiles before running doctor again",
    )?;
    crate::repositories::append(paths, &mut manifest, &lock.repositories)?;
    let recorded = sync::owned_links(paths)
        .context("check state.toml; restore a valid state file before running doctor again")?;
    let mut out = Vec::new();
    check_lock_and_tools(paths, active, &manifest, &lock, &mut out);
    crate::export::append(paths, &mut manifest, &lock.commands, &BTreeSet::new())?;
    check_skills_and_links(paths, active, &manifest, &lock, &recorded, &mut out);
    check_plugins(paths, active, &manifest, &lock, &mut out)?;
    Ok(out)
}

fn check_lock_and_tools(
    paths: &Paths,
    active: &Active,
    manifest: &Manifest,
    lock: &Lock,
    out: &mut Vec<Diagnostic>,
) {
    let lock_path = paths.lock();
    for alias in crate::repositories::pending(manifest, &lock.repositories, active) {
        out.push(Diagnostic::missing_source(paths, &alias));
    }
    for name in lock.skills.keys() {
        if !manifest.keeps_git_pin(name, active) {
            out.push(Diagnostic::new(
                "stale-lock",
                Some(name),
                Some(lock_path.clone()),
                "git lock entry is no longer selected by the manifest",
                "Run skl sync to reconcile the lockfile.",
            ));
        }
    }
    for (name, entry) in &lock.commands {
        if let Some(alias) = &entry.repository
            && manifest
                .apps
                .get(alias)
                .is_none_or(|app| app.enabled(active) && !app.selects(name))
        {
            out.push(Diagnostic::new(
                "stale-lock",
                Some(name),
                Some(lock_path.clone()),
                format!("source `{alias}` lock entry is no longer selected by the manifest"),
                "Run skl sync to reconcile the lockfile.",
            ));
        }
    }
    for (alias, coverage) in &lock.repositories {
        if coverage.producer.is_some()
            && manifest
                .apps
                .get(alias)
                .is_none_or(|app| app.enabled(active) && app.skills.is_some())
        {
            out.push(Diagnostic::new(
                "stale-lock",
                None,
                Some(lock_path.clone()),
                format!("source `{alias}` wildcard coverage no longer matches the selection"),
                "Run skl sync to reconcile the lockfile.",
            ));
        }
    }
    let needs_git = manifest
        .skills
        .iter()
        .any(|s| s.enabled(active) && matches!(s.origin, Origin::Git(_)))
        || manifest.plugins.iter().any(|p| p.enabled(active));
    if needs_git {
        for tool in ["git", "tar"] {
            if !available(tool) {
                out.push(Diagnostic::new(
                    "missing-tool",
                    None,
                    None,
                    format!("`{tool}` is not executable on PATH"),
                    "Install the required tool or correct PATH before running skl sync.",
                ));
            }
        }
    }
    for (alias, app) in &manifest.apps {
        if app.enabled(active)
            && !app.is_empty()
            && let Ok(tool) = app.producer.program()
            && !available(tool)
        {
            out.push(Diagnostic::new(
                "missing-tool",
                None,
                None,
                format!("`{tool}` for source `{alias}` is not executable on PATH"),
                "Install the app before refreshing its skills; cached skills can still be used with skl sync --locked.",
            ));
        }
    }
}

fn check_skills_and_links(
    paths: &Paths,
    active: &Active,
    manifest: &Manifest,
    lock: &Lock,
    recorded: &BTreeMap<PathBuf, PathBuf>,
    out: &mut Vec<Diagnostic>,
) {
    let mut expected = BTreeMap::new();
    let mut selected = BTreeSet::new();
    for skill in manifest.skills.iter().filter(|s| s.enabled(active)) {
        for agent in &skill.targets.agents {
            selected.insert(agent.dir.join(&skill.name));
        }
        let (target, cached) = match &skill.origin {
            Origin::Local(dir) | Origin::OptionalLocal(dir) => (dir.clone(), false),
            Origin::App(dir) => (dir.clone(), true),
            Origin::Command(_) => {
                let Some(entry) = lock.commands.get(&skill.name) else {
                    continue;
                };
                (crate::app::skill_dir(paths, &skill.name, entry), true)
            }
            Origin::Git(origin) => {
                let Some(entry) = lock.skills.get(&skill.name).filter(|e| e.matches(origin)) else {
                    out.push(Diagnostic::new(
                        "not-locked",
                        Some(&skill.name),
                        Some(paths.lock()),
                        "no matching lock entry",
                        "Run skl sync to resolve the manifest and update the lockfile.",
                    ));
                    continue;
                };
                (
                    paths.store_dir(&origin.repo.url, &entry.commit, &entry.subdir),
                    true,
                )
            }
        };
        check_skill_content(&skill.name, &target, cached, out);
        for agent in &skill.targets.agents {
            let link = agent.dir.join(&skill.name);
            if link != target {
                expected.insert(link, (target.clone(), skill.name.clone()));
            }
        }
    }
    for (path, (target, name)) in &expected {
        check_link(out, path, target, recorded.get(path), Some(name));
    }
    for (path, target) in recorded {
        if expected.contains_key(path) {
            continue;
        }
        if !selected.contains(path) {
            out.push(Diagnostic::new(
                "stale-state",
                None,
                Some(path.clone()),
                "recorded link is no longer selected by the manifest, profiles, or OS",
                "Run skl sync to reconcile stale state; only links that still match their recorded targets will be removed.",
            ));
        }
        check_link(out, path, target, Some(target), None);
    }
}

fn check_skill_content(name: &str, target: &Path, cached: bool, out: &mut Vec<Diagnostic>) {
    let skill_file = target.join("SKILL.md");
    let metadata = if cached {
        fs::symlink_metadata(&skill_file)
    } else {
        fs::metadata(&skill_file)
    };
    let readable = metadata.is_ok_and(|m| m.is_file())
        && fs::File::open(&skill_file)
            .and_then(|mut file| file.read(&mut [0; 1]))
            .is_ok();
    if !readable {
        out.push(Diagnostic::new(
            if cached { "invalid-cache" } else { "missing-local-skill" },
            Some(name),
            Some(skill_file),
            "SKILL.md is missing, unreadable, or not a regular file",
            if cached {
                "Restore the cached skill from a trusted copy, or move its skill directory aside and run skl sync to reinstall it."
            } else {
                "Restore a readable SKILL.md at the configured local path, check permissions, or correct the manifest path."
            },
        ));
    }
}

fn check_plugins(
    paths: &Paths,
    active: &Active,
    manifest: &Manifest,
    lock: &Lock,
    out: &mut Vec<Diagnostic>,
) -> Result<()> {
    let state = crate::plugins::State::load(paths).context(
        "check plugins/state.toml; restore a valid state file before running doctor again",
    )?;
    for name in lock.plugins.keys() {
        if !manifest.plugins.iter().any(|p| &p.name == name) {
            out.push(Diagnostic::new(
                "stale-lock",
                Some(name),
                Some(paths.lock()),
                "plugin lock entry is no longer in the manifest",
                "Run skl sync to reconcile the lockfile.",
            ));
        }
    }
    for record in &state.installed {
        if !manifest.plugins.iter().any(|p| p.name == record.name) {
            out.push(Diagnostic::new(
                "stale-plugin",
                Some(&record.name),
                Some(crate::plugins::State::path(paths)),
                format!(
                    "{} is installed in {} but no longer in the manifest",
                    record.id, record.agent
                ),
                "Run skl sync to uninstall plugins skl installed.",
            ));
        }
    }
    for plugin in &manifest.plugins {
        let report = crate::plugins::report(paths, active, plugin, lock, &state)?;
        if report.selection.enabled && !report.lock_matches {
            out.push(Diagnostic::new(
                "not-locked",
                Some(&plugin.name),
                Some(paths.lock()),
                "no matching plugin lock entry",
                "Run skl sync to resolve the manifest and update the lockfile.",
            ));
        }
        for agent in &report.agents {
            check_plugin_agent(&plugin.name, agent, out);
        }
    }
    Ok(())
}

fn check_plugin_agent(
    plugin_name: &str,
    agent: &crate::plugins::AgentReport,
    out: &mut Vec<Diagnostic>,
) {
    let diagnostic = match agent.status {
        InstallStatus::Unavailable | InstallStatus::Disabled => return,
        InstallStatus::Installed => None,
        InstallStatus::NotInstalled => Some((
            "plugin-not-installed",
            format!("not installed in {}", agent.agent),
            "Run skl sync to install plugins.",
        )),
        InstallStatus::Outdated => Some((
            "outdated-plugin",
            format!("{} has an older commit or folder installed", agent.agent),
            "Run skl sync to update plugins.",
        )),
        InstallStatus::Changed => Some((
            "plugin-changed",
            format!("{}'s copy changed since skl made it", agent.agent),
            "Move the copy aside and run skl sync to reinstall it, or remove the plugin from the manifest to keep your copy.",
        )),
        InstallStatus::Stale => Some((
            "stale-plugin",
            format!("installed in {} but no longer selected", agent.agent),
            "Run skl sync to uninstall plugins skl installed.",
        )),
    };
    if let Some((code, message, remedy)) = diagnostic {
        out.push(Diagnostic::new(
            code,
            Some(plugin_name),
            agent.install_path.clone(),
            message,
            remedy,
        ));
    }
    if let Some(path) = agent
        .content_path
        .as_ref()
        .filter(|_| !agent.content_available)
    {
        out.push(Diagnostic::new(
            "invalid-cache",
            Some(plugin_name),
            Some(path.clone()),
            format!("the store has no plugin {} reads", agent.agent),
            "Move the plugin's store directory aside and run skl sync to unpack it again.",
        ));
    }
    if agent.agent != Harness::Cursor
        && agent.status == InstallStatus::Installed
        && let (Some(link), Some(target)) = (&agent.install_path, &agent.recorded_target)
    {
        check_link(out, link, target, Some(target), Some(plugin_name));
    }
}

fn check_link(
    out: &mut Vec<Diagnostic>,
    path: &Path,
    desired: &Path,
    recorded: Option<&PathBuf>,
    skill: Option<&str>,
) {
    let diag = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => (
            "missing-link",
            "link is missing".into(),
            "Run skl sync to create missing links.",
        ),
        Err(e) => (
            "unreadable-link",
            e.to_string(),
            "Check permissions on the link and its parent directories.",
        ),
        Ok(_) => match fs::read_link(path) {
            Ok(actual) if actual == desired || recorded == Some(&actual) => {
                if actual != desired {
                    out.push(Diagnostic::new(
                        "outdated-link",
                        skill,
                        Some(path.into()),
                        "owned link points to an older installation",
                        "Run skl sync to repoint this owned link.",
                    ));
                }
                if !path.exists() {
                    out.push(Diagnostic::new(
                        "broken-link",
                        skill,
                        Some(path.into()),
                        "link target is missing or inaccessible",
                        "Restore the skill target and check its permissions, then run skl sync.",
                    ));
                }
                return;
            }
            _ => (
                "link-conflict",
                "path is not an owned link with its recorded target".into(),
                "Move this user-owned path aside, or use skl sync --force to back it up before replacement.",
            ),
        },
    };
    out.push(Diagnostic::new(
        diag.0,
        skill,
        Some(path.into()),
        diag.1,
        diag.2,
    ));
}

fn available(tool: &str) -> bool {
    crate::app::executable(tool).ok().flatten().is_some()
}
