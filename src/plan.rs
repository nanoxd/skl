//! Saved plans are review artifacts, not signatures. Treat them as trusted input.
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    git::Git,
    lock::Lock,
    manifest::{self, Origin},
    paths::Paths,
    profile::Active,
};

/// Reviewed app content keyed by skill name.
pub type Snapshots = BTreeMap<String, crate::export::Snapshot>;

/// Plans carrying plugins. Plans without them stay version 3.
const PLAN: u32 = 4;
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// A folder at a commit, as git names its tree.
fn tree(commit: &str, dir: &str) -> String {
    if dir.is_empty() {
        commit.to_owned()
    } else {
        format!("{commit}:{dir}")
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Context {
    manifest: Option<String>,
    lock: Option<String>,
    home: PathBuf,
    config: PathBuf,
    data: PathBuf,
    profiles: Vec<String>,
    os: String,
    destinations: BTreeMap<String, Vec<PathBuf>>,
    local_paths: BTreeMap<String, PathBuf>,
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

fn absolute(path: &Path) -> Result<PathBuf> {
    // Resolve existing ancestors too, including aliases to currently absent paths.
    if let Ok(real) = path.canonicalize() {
        return Ok(real);
    }
    let path = std::path::absolute(path)?;
    let parent = path.parent().context("path has no parent")?;
    Ok(absolute(parent)?.join(path.file_name().context("path has no filename")?))
}

impl Context {
    pub fn read(paths: &Paths, active: &Active) -> Result<Self> {
        let mut profiles = active.names.clone();
        profiles.sort();
        let parsed = manifest::load(paths)?;
        let mut destinations = BTreeMap::new();
        let mut local_paths = BTreeMap::new();
        let skills = parsed.skills;
        for (alias, group) in &parsed.repositories {
            let skill = group.skill(alias, &parsed.agents, paths)?;
            destinations.insert(
                format!("source:{alias}"),
                skill
                    .targets
                    .agents
                    .iter()
                    .map(|a| absolute(&a.dir))
                    .collect::<Result<Vec<_>>>()?,
            );
        }
        for (alias, app) in &parsed.apps {
            let mut dirs = Vec::new();
            for agent in app
                .overrides
                .values()
                .chain([&app.defaults])
                .flat_map(|t| &t.agents)
            {
                let dir = absolute(&agent.dir)?;
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
            destinations.insert(format!("source:{alias}"), dirs);
        }
        for skill in skills {
            destinations.insert(
                format!("skill:{}", skill.name),
                skill
                    .targets
                    .agents
                    .iter()
                    .map(|a| absolute(&a.dir))
                    .collect::<Result<Vec<_>>>()?,
            );
            if let Origin::Local(dir) | Origin::OptionalLocal(dir) = skill.origin {
                local_paths.insert(skill.name, absolute(&dir)?);
            }
        }
        Ok(Self {
            destinations,
            local_paths,
            manifest: read_optional(&paths.manifest())?,
            lock: read_optional(&paths.lock())?,
            home: absolute(&paths.home)?,
            config: absolute(&paths.config)?,
            data: absolute(&paths.data)?,
            profiles,
            os: std::env::consts::OS.into(),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    version: u32,
    context: Context,
    pub names: Vec<String>,
    pub target: Lock,
    /// Full patches are stored with the exact target commits for review.
    changes: BTreeMap<String, String>,
    /// Reviewed content of app source members, which can't be fetched again.
    #[serde(default)]
    pub app_snapshots: Snapshots,
    checksum: String,
}

impl Plan {
    fn checksum(&self) -> Result<String> {
        #[derive(Serialize)]
        struct Payload<'a> {
            context: &'a Context,
            names: &'a [String],
            target: &'a Lock,
            changes: &'a BTreeMap<String, String>,
            app_snapshots: &'a Snapshots,
        }
        // A new plan field needs an explicit checksum decision. Version is
        // checked separately and the checksum cannot cover itself.
        let Self {
            version: _,
            context,
            names,
            target,
            changes,
            app_snapshots,
            checksum: _,
        } = self;
        let payload = Payload {
            context,
            names,
            target,
            changes,
            app_snapshots,
        };
        Ok(Sha256::digest(toml::to_string(&payload)?.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect())
    }

    pub fn load(file: &Path, paths: &Paths, active: &Active) -> Result<Self> {
        let plan: Self = toml::from_str(
            &fs::read_to_string(file)
                .with_context(|| format!("reading plan {}", paths.tilde(file)))?,
        )
        .with_context(|| format!("invalid update plan {}", paths.tilde(file)))?;
        // Version 4 plans carry plugins, which an older skl would drop.
        if plan.version
            != if plan.target.plugins.is_empty() {
                3
            } else {
                PLAN
            }
        {
            bail!("unsupported update plan version {}", plan.version);
        }
        if plan.context != Context::read(paths, active)? {
            bail!(
                "update plan is stale: manifest, lock, profiles, OS or machine paths changed; generate a new plan"
            );
        }
        if plan.checksum != plan.checksum()? {
            bail!("update plan checksum mismatch; generate a new plan instead of editing it");
        }
        let mut manifest = manifest::load(paths)?;
        let old = Lock::load(&paths.lock())?;
        for (alias, group) in &manifest.repositories {
            let coverage = plan.target.repositories.get(alias);
            let enabled = group.skill(alias, &manifest.agents, paths)?.enabled(active);
            if !enabled {
                if coverage != old.repositories.get(alias) {
                    bail!("plan changes inactive source `{alias}`");
                }
            } else {
                let coverage = coverage.context("plan missing wildcard coverage")?;
                if !crate::repositories::matches(group, coverage, &manifest.agents, paths)? {
                    bail!("plan wildcard source mismatch");
                }
            }
        }
        for (alias, app) in &manifest.apps {
            let coverage = plan.target.repositories.get(alias);
            if !app.enabled(active) {
                if coverage != old.repositories.get(alias) {
                    bail!("plan changes inactive source `{alias}`");
                }
            } else if coverage.is_some_and(|c| {
                // An unrelated update keeps coverage from an earlier command.
                (app.skills.is_some() || c.producer.as_ref() != Some(&app.producer))
                    && Some(c) != old.repositories.get(alias)
            }) {
                bail!("plan wildcard source mismatch");
            }
        }
        if plan.target.repositories.keys().any(|alias| {
            !manifest.repositories.contains_key(alias) && !manifest.apps.contains_key(alias)
        }) {
            bail!("unexpected source in plan");
        }
        for coverage in plan.target.repositories.values() {
            for (name, subdir) in &coverage.members {
                manifest::validate_name(name)?;
                if subdir.starts_with('/')
                    || (!subdir.is_empty()
                        && subdir
                            .split('/')
                            .any(|part| matches!(part, "" | "." | "..")))
                {
                    bail!("invalid repository directory for `{name}` in update plan");
                }
            }
        }
        crate::repositories::append(paths, &mut manifest, &plan.target.repositories)?;
        // Plans never run single-skill commands, so those entries must not change.
        for (name, entry) in old.commands.iter().chain(&plan.target.commands) {
            if entry.repository.is_none()
                && plan.target.commands.get(name) != old.commands.get(name)
            {
                bail!("plan changes command import `{name}`");
            }
        }
        for (name, entry) in &old.commands {
            if let Some(alias) = &entry.repository
                && manifest
                    .apps
                    .get(alias)
                    .is_some_and(|app| !app.enabled(active))
                && plan.target.commands.get(name) != Some(entry)
            {
                bail!("plan changes inactive source `{alias}`");
            }
        }
        for (name, entry) in &plan.target.commands {
            let Some(alias) = &entry.repository else {
                continue;
            };
            manifest::validate_name(name)?;
            let app = manifest
                .apps
                .get(alias)
                .context("unexpected app source in plan")?;
            let kept = old.commands.get(name) == Some(entry);
            if app.enabled(active)
                && (!app.selects(name) || (entry.producer != app.producer && !kept))
            {
                bail!("unexpected app skill in plan");
            }
            if let Some(snapshot) = plan.app_snapshots.get(name) {
                snapshot.verify(&entry.snapshot)?;
            } else if old.commands.get(name) != Some(entry) {
                bail!("plan missing app snapshot for `{name}`");
            }
        }
        if plan.app_snapshots.keys().any(|name| {
            !plan
                .target
                .commands
                .get(name)
                .is_some_and(|e| e.repository.is_some())
        }) {
            bail!("unexpected app snapshot in plan");
        }

        // Moving app snapshots into `[commands]` upgrades older locks, and plugins
        // need version 4.
        let version = if plan.target.plugins.is_empty() {
            [old.version, crate::lock::VERSION].contains(&plan.target.version)
                && plan.target.version != crate::lock::PLUGINS
        } else {
            plan.target.version == crate::lock::PLUGINS
        };
        if !version {
            bail!("invalid update plan lock metadata");
        }
        let mut plugins = BTreeMap::new();
        for plugin in &manifest.plugins {
            let previous = old.plugins.get(&plugin.name);
            if !plugin.enabled(active) {
                if let Some(entry) = previous {
                    plugins.insert(plugin.name.clone(), entry.clone());
                }
                continue;
            }
            let entry = plan
                .target
                .plugins
                .get(&plugin.name)
                .with_context(|| format!("update plan is missing plugin `{}`", plugin.name))?;
            if !entry.matches(plugin)
                || ![40, 64].contains(&entry.commit.len())
                || !entry.commit.bytes().all(|b| b.is_ascii_hexdigit())
                || entry.subdirs.values().any(|dir| {
                    dir.starts_with('/')
                        || (!dir.is_empty()
                            && dir.split('/').any(|part| matches!(part, "" | "." | "..")))
                })
            {
                bail!("invalid update plan entry for plugin `{}`", plugin.name);
            }
            let selected = plan.names.is_empty() || plan.names.contains(&plugin.name);
            if !selected && previous.is_some_and(|e| e.matches(plugin) && e != entry) {
                bail!("update plan changes unselected plugin `{}`", plugin.name);
            }
            plugins.insert(plugin.name.clone(), entry.clone());
        }
        if plugins != plan.target.plugins {
            bail!("update plan has unexpected or changed inactive plugins");
        }
        let mut expected = BTreeMap::new();
        for skill in &manifest.skills {
            if !skill.enabled(active) {
                if let Some(entry) = old.skills.get(&skill.name) {
                    expected.insert(skill.name.clone(), entry.clone());
                }
                continue;
            }
            if let Origin::Git(origin) = &skill.origin {
                let entry = plan
                    .target
                    .skills
                    .get(&skill.name)
                    .with_context(|| format!("update plan is missing `{}`", skill.name))?;
                if !entry.matches(origin)
                    || ![40, 64].contains(&entry.commit.len())
                    || !entry.commit.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    bail!("invalid update plan entry for `{}`", skill.name);
                }
                let selected = plan.names.is_empty() || plan.names.contains(&skill.name);
                if !selected
                    && old
                        .skills
                        .get(&skill.name)
                        .is_some_and(|e| e.matches(origin) && e != entry)
                {
                    bail!("update plan changes unselected skill `{}`", skill.name);
                }
                expected.insert(skill.name.clone(), entry.clone());
            }
        }
        if expected != plan.target.skills {
            bail!("update plan has unexpected or changed inactive skills");
        }
        Ok(plan)
    }

    pub fn save(
        file: &Path,
        paths: &Paths,
        active: &Active,
        context: Context,
        names: Vec<String>,
        artifact: (Lock, Snapshots),
        git: &Git,
    ) -> Result<()> {
        let (target, app_snapshots) = artifact;
        if context != Context::read(paths, active)? {
            bail!("manifest or lock changed while planning; generate a new plan");
        }
        let manifest = manifest::load(paths)?;
        let output = absolute(file)?;
        let mut protected = vec![absolute(&paths.config)?, absolute(&paths.data)?];
        protected.extend(context.destinations.values().flatten().cloned());
        for skill in &manifest.skills {
            protected.extend(
                skill
                    .targets
                    .agents
                    .iter()
                    .map(|a| absolute(&a.dir))
                    .collect::<Result<Vec<_>>>()?,
            );
            if let Origin::Local(dir) | Origin::OptionalLocal(dir) = &skill.origin {
                protected.push(absolute(dir)?);
            }
        }
        if protected.iter().any(|dir| output.starts_with(dir)) {
            bail!("save update plans outside skl config, data, agent and local skill directories");
        }
        let old = Lock::load(&paths.lock())?;
        let mut changes = BTreeMap::new();
        for (name, entry) in &target.skills {
            if old.skills.get(name) == Some(entry) {
                continue;
            }
            let url = manifest::source_url(&entry.source)?;
            let repo = git.ensure_commit(&url, &entry.commit)?;
            let patch =
                if let Some(previous) = old.skills.get(name).filter(|p| p.source == entry.source) {
                    crate::sync::describe_change(git, previous, entry, &url, true)?
                } else {
                    git.diff(&repo, EMPTY_TREE, &tree(&entry.commit, &entry.subdir), true)?
                };
            changes.insert(name.clone(), patch);
        }
        for (name, snapshot) in &app_snapshots {
            let entry = &target.commands[name];
            snapshot.verify(&entry.snapshot)?;
            let previous = crate::export::member(&old, name);
            if let Some(previous) = previous {
                crate::export::Snapshot::capture(&crate::export::stored(paths, name, previous))?
                    .verify(&previous.snapshot)?;
            }
            if previous != Some(entry) {
                let previous = previous.map(|e| crate::export::stored(paths, name, e));
                changes.insert(
                    format!("app:{name}"),
                    snapshot.review(match &previous {
                        Some(dir) if !dir.join("SKILL.md").is_file() => bail!("previous app content for `{name}` is unavailable; cannot review its changes"),
                        value => value.as_deref(),
                    }, false)?,
                );
            }
        }
        for (name, entry) in &old.commands {
            if entry.repository.is_some() && !target.commands.contains_key(name) {
                let previous = crate::export::stored(paths, name, entry);
                let snapshot = crate::export::Snapshot::capture(&previous)?;
                snapshot.verify(&entry.snapshot)?;
                changes.insert(format!("removed:app:{name}"), snapshot.review(None, true)?);
            }
        }
        for (name, entry) in &old.skills {
            if !target.skills.contains_key(name) {
                let url = manifest::source_url(&entry.source)?;
                let repo = git.ensure_commit(&url, &entry.commit)?;
                changes.insert(
                    format!("removed:{name}"),
                    git.diff(&repo, &tree(&entry.commit, &entry.subdir), EMPTY_TREE, true)?,
                );
            }
        }
        for (name, entry) in &target.plugins {
            let previous = old.plugins.get(name);
            if previous == Some(entry) {
                continue;
            }
            let url = manifest::source_url(&entry.source)?;
            let repo = git.ensure_commit(&url, &entry.commit)?;
            let mut seen = std::collections::BTreeSet::new();
            let mut patches = Vec::new();
            for dir in entry.subdirs.values().filter(|d| seen.insert(*d)) {
                let from = match previous.filter(|p| p.source == entry.source) {
                    Some(p) => {
                        git.ensure_commit(&url, &p.commit)?;
                        // Compare with the same folder when the previous commit had it.
                        let old_dir = p.subdirs.values().find(|d| *d == dir).unwrap_or(dir);
                        tree(&p.commit, old_dir)
                    }
                    None => EMPTY_TREE.to_owned(),
                };
                patches.push(git.diff(&repo, &from, &tree(&entry.commit, dir), true)?);
            }
            changes.insert(format!("plugin:{name}"), patches.join("\n"));
        }
        for (name, entry) in &old.plugins {
            if !target.plugins.contains_key(name) {
                let url = manifest::source_url(&entry.source)?;
                let repo = git.ensure_commit(&url, &entry.commit)?;
                let mut seen = std::collections::BTreeSet::new();
                let mut patches = Vec::new();
                for dir in entry.subdirs.values().filter(|d| seen.insert(*d)) {
                    patches.push(git.diff(&repo, &tree(&entry.commit, dir), EMPTY_TREE, true)?);
                }
                changes.insert(format!("removed:plugin:{name}"), patches.join("\n"));
            }
        }
        let mut plan = Self {
            version: if target.plugins.is_empty() { 3 } else { PLAN },
            context,
            names,
            target,
            app_snapshots,
            changes,
            checksum: String::new(),
        };
        plan.checksum = plan.checksum()?;
        let text = toml::to_string_pretty(&plan)?;
        let mut temporary =
            tempfile::NamedTempFile::new_in(output.parent().context("plan output has no parent")?)?;
        temporary.write_all(text.as_bytes())?;
        temporary.flush()?;
        temporary.persist_noclobber(&output).with_context(|| {
            format!(
                "saving plan {} (output must not already exist)",
                paths.tilde(file)
            )
        })?;
        Ok(())
    }
}
