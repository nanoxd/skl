//! Saved plans are review artifacts, not signatures. Treat them as trusted input.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::git::Git;
use crate::lock::Lock;
use crate::manifest::{self, Manifest, Origin};
use crate::paths::{
    Paths, hex_sha256, is_hex, is_valid_subdir, read_optional, resolve_ancestors, tree_spec,
};
use crate::profile::Active;

/// Reviewed app content keyed by skill name.
pub type Snapshots = BTreeMap<String, crate::export::Snapshot>;

/// Plans carrying plugins. Plans without them stay version 3.
const PLAN: u32 = 4;
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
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

impl Context {
    pub fn read(paths: &Paths, active: &Active) -> Result<Self> {
        let mut profiles = active.names.clone();
        profiles.sort();
        let parsed = manifest::load(paths)?;
        let read = |path: PathBuf| {
            read_optional(&path).with_context(|| format!("reading {}", path.display()))
        };
        let dirs = |targets: &manifest::Targets| {
            targets
                .agents
                .iter()
                .map(|a| resolve_ancestors(&a.dir))
                .collect::<Result<Vec<_>>>()
        };
        let mut destinations = BTreeMap::new();
        let mut local_paths = BTreeMap::new();
        for (alias, group) in &parsed.repositories {
            destinations.insert(format!("source:{alias}"), dirs(&group.targets)?);
        }
        for (alias, app) in &parsed.apps {
            let mut dirs = Vec::new();
            for agent in app
                .overrides
                .values()
                .chain([&app.defaults])
                .flat_map(|t| &t.agents)
            {
                let dir = resolve_ancestors(&agent.dir)?;
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
            destinations.insert(format!("source:{alias}"), dirs);
        }
        for skill in parsed.skills {
            destinations.insert(format!("skill:{}", skill.name), dirs(&skill.targets)?);
            if let Origin::Local(dir) | Origin::OptionalLocal(dir) = skill.origin {
                local_paths.insert(skill.name, resolve_ancestors(&dir)?);
            }
        }
        Ok(Self {
            destinations,
            local_paths,
            manifest: read(paths.manifest())?,
            lock: read(paths.lock())?,
            home: resolve_ancestors(&paths.home)?,
            config: resolve_ancestors(&paths.config)?,
            data: resolve_ancestors(&paths.data)?,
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
    fn version_for(target: &Lock) -> u32 {
        if target.plugins.is_empty() { 3 } else { PLAN }
    }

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
        Ok(hex_sha256(toml::to_string(&payload)?.as_bytes()))
    }

    pub fn load(file: &Path, paths: &Paths, active: &Active) -> Result<Self> {
        let plan: Self = toml::from_str(
            &fs::read_to_string(file)
                .with_context(|| format!("reading plan {}", paths.tilde(file)))?,
        )
        .with_context(|| format!("invalid update plan {}", paths.tilde(file)))?;
        // Version 4 plans carry plugins, which an older skl would drop.
        if plan.version != Self::version_for(&plan.target) {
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
        validate_plan_sources(&plan, &manifest, &old, active)?;
        crate::repositories::append(paths, &mut manifest, &plan.target.repositories)?;
        validate_plan_commands(&plan, &manifest, &old, active)?;
        validate_plan_version(&plan, &old)?;
        validate_plan_plugins(&plan, &manifest, &old, active)?;
        validate_plan_skills(&plan, &manifest, &old, active)?;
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
        let output = validate_plan_output_path(file, &context)?;
        let old = Lock::load(&paths.lock())?;
        let mut changes = BTreeMap::new();
        collect_skill_patches(&old, &target, git, &mut changes)?;
        collect_app_patches(paths, &old, &target, &app_snapshots, &mut changes)?;
        collect_plugin_patches(&old, &target, git, &mut changes)?;
        let mut plan = Self {
            version: Self::version_for(&target),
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

fn valid_commit_hash(commit: &str) -> bool {
    is_hex(commit, 40) || is_hex(commit, 64)
}

fn validate_plan_sources(
    plan: &Plan,
    manifest: &Manifest,
    old: &Lock,
    active: &Active,
) -> Result<()> {
    for (alias, group) in &manifest.repositories {
        let coverage = plan.target.repositories.get(alias);
        if !group.enabled(active) {
            if coverage != old.repositories.get(alias) {
                bail!("plan changes inactive source `{alias}`");
            }
        } else {
            let coverage = coverage.context("plan missing wildcard coverage")?;
            ensure!(
                group.matches_coverage(coverage),
                "plan wildcard source mismatch"
            );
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
            if !is_valid_subdir(subdir) {
                bail!("invalid repository directory for `{name}` in update plan");
            }
        }
    }
    Ok(())
}

fn validate_plan_commands(
    plan: &Plan,
    manifest: &Manifest,
    old: &Lock,
    active: &Active,
) -> Result<()> {
    // Plans never run single-skill commands, so those entries must not change.
    for (name, entry) in old.commands.iter().chain(&plan.target.commands) {
        if entry.repository.is_none() && plan.target.commands.get(name) != old.commands.get(name) {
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
        if app.enabled(active) && (!app.selects(name) || (entry.producer != app.producer && !kept))
        {
            bail!("unexpected app skill in plan");
        }
        if let Some(snapshot) = plan.app_snapshots.get(name) {
            snapshot.verify(&entry.snapshot)?;
        } else if !kept {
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
    Ok(())
}

fn validate_plan_version(plan: &Plan, old: &Lock) -> Result<()> {
    let valid = if plan.target.plugins.is_empty() {
        [old.version, crate::lock::VERSION].contains(&plan.target.version)
            && plan.target.version != crate::lock::PLUGINS
    } else {
        plan.target.version == crate::lock::PLUGINS
    };
    ensure!(valid, "invalid update plan lock metadata");
    Ok(())
}

fn validate_plan_plugins(
    plan: &Plan,
    manifest: &Manifest,
    old: &Lock,
    active: &Active,
) -> Result<()> {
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
            || !valid_commit_hash(&entry.commit)
            || entry.subdirs.values().any(|dir| !is_valid_subdir(dir))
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
    Ok(())
}

fn validate_plan_skills(
    plan: &Plan,
    manifest: &Manifest,
    old: &Lock,
    active: &Active,
) -> Result<()> {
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
            if !entry.matches(origin) || !valid_commit_hash(&entry.commit) {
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
    Ok(())
}

fn validate_plan_output_path(file: &Path, context: &Context) -> Result<PathBuf> {
    let output = resolve_ancestors(file)?;
    // Context was just rechecked, including the canonical roots and every destination.
    let protected = [&context.config, &context.data]
        .into_iter()
        .chain(context.destinations.values().flatten())
        .chain(context.local_paths.values());
    if protected.into_iter().any(|dir| output.starts_with(dir)) {
        bail!("save update plans outside skl config, data, agent and local skill directories");
    }
    Ok(output)
}

fn collect_skill_patches(
    old: &Lock,
    target: &Lock,
    git: &Git,
    changes: &mut BTreeMap<String, String>,
) -> Result<()> {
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
                git.diff(
                    &repo,
                    EMPTY_TREE,
                    &tree_spec(&entry.commit, &entry.subdir),
                    true,
                )?
            };
        changes.insert(name.clone(), patch);
    }
    for (name, entry) in &old.skills {
        if !target.skills.contains_key(name) {
            let url = manifest::source_url(&entry.source)?;
            let repo = git.ensure_commit(&url, &entry.commit)?;
            changes.insert(
                format!("removed:{name}"),
                git.diff(
                    &repo,
                    &tree_spec(&entry.commit, &entry.subdir),
                    EMPTY_TREE,
                    true,
                )?,
            );
        }
    }
    Ok(())
}

fn collect_app_patches(
    paths: &Paths,
    old: &Lock,
    target: &Lock,
    app_snapshots: &Snapshots,
    changes: &mut BTreeMap<String, String>,
) -> Result<()> {
    for (name, snapshot) in app_snapshots {
        let entry = target
            .commands
            .get(name)
            .with_context(|| format!("missing target lock entry for app snapshot `{name}`"))?;
        snapshot.verify(&entry.snapshot)?;
        let previous = crate::export::member(old, name);
        if let Some(previous) = previous {
            crate::export::Snapshot::capture(&crate::export::stored(paths, name, previous))?
                .verify(&previous.snapshot)?;
        }
        if previous != Some(entry) {
            let previous_dir = previous.map(|e| crate::export::stored(paths, name, e));
            let base = match &previous_dir {
                Some(dir) if !dir.join("SKILL.md").is_file() => {
                    bail!(
                        "previous app content for `{name}` is unavailable; cannot review its changes"
                    )
                }
                value => value.as_deref(),
            };
            changes.insert(format!("app:{name}"), snapshot.diff(base, false, true)?);
        }
    }
    for (name, entry) in &old.commands {
        if entry.repository.is_some() && !target.commands.contains_key(name) {
            let previous = crate::export::stored(paths, name, entry);
            let snapshot = crate::export::Snapshot::capture(&previous)?;
            snapshot.verify(&entry.snapshot)?;
            changes.insert(
                format!("removed:app:{name}"),
                snapshot.diff(None, true, true)?,
            );
        }
    }
    Ok(())
}

fn collect_plugin_patches(
    old: &Lock,
    target: &Lock,
    git: &Git,
    changes: &mut BTreeMap<String, String>,
) -> Result<()> {
    for (name, entry) in &target.plugins {
        let previous = old.plugins.get(name);
        if previous == Some(entry) {
            continue;
        }
        let url = manifest::source_url(&entry.source)?;
        let repo = git.ensure_commit(&url, &entry.commit)?;
        let mut seen = BTreeSet::new();
        let mut patches = Vec::new();
        for dir in entry.subdirs.values().filter(|d| seen.insert(*d)) {
            let from = match previous.filter(|p| p.source == entry.source) {
                Some(p) => {
                    git.ensure_commit(&url, &p.commit)?;
                    tree_spec(&p.commit, dir)
                }
                None => EMPTY_TREE.to_owned(),
            };
            patches.push(git.diff(&repo, &from, &tree_spec(&entry.commit, dir), true)?);
        }
        changes.insert(format!("plugin:{name}"), patches.join("\n"));
    }
    for (name, entry) in &old.plugins {
        if !target.plugins.contains_key(name) {
            let url = manifest::source_url(&entry.source)?;
            let repo = git.ensure_commit(&url, &entry.commit)?;
            let mut seen = BTreeSet::new();
            let mut patches = Vec::new();
            for dir in entry.subdirs.values().filter(|d| seen.insert(*d)) {
                patches.push(git.diff(&repo, &tree_spec(&entry.commit, dir), EMPTY_TREE, true)?);
            }
            changes.insert(format!("removed:plugin:{name}"), patches.join("\n"));
        }
    }
    Ok(())
}
