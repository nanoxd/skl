use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::git::{self, Git};
use crate::lock::{CommandSkill, Lock, LockedPlugin, LockedSkill};
use crate::manifest::{self, GitOrigin, Manifest, Origin};
use crate::paths::{Paths, file_name, read_optional, short_sha, tree_spec};
use crate::plugins::{self, Plugin};
use crate::profile::Active;
use crate::repositories::Coverage;

/// A fetch is shared across skills and refs resolving to the same commit.
#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
struct CommitKey {
    url: String,
    commit: String,
}

#[derive(Default)]
pub struct Options {
    pub dry_run: bool,
    pub run_commands: bool,
    pub force: bool,
    /// Fail instead of changing the lock, for checking that a machine matches it.
    pub locked: bool,
    /// Skills to move to the newest commit of their ref. Empty means all of them.
    pub update: Option<Vec<String>>,
    /// Print the full diff of each changed skill, not just which files changed.
    pub patch: bool,
    pub plan: Option<PlanRequest>,
}

pub enum PlanRequest {
    Create(PathBuf),
    Apply(PathBuf),
}

/// Brings the lock, the store and every agent's links in line with the manifest.
/// Returns false when some skill or link couldn't be put in place.
pub fn run(paths: &Paths, active: &Active, mut opts: Options) -> Result<bool> {
    let manifest = manifest::load(paths)?;
    if opts.plan.is_some()
        && (manifest
            .skills
            .iter()
            .any(|s| matches!(s.origin, Origin::Command(_)))
            || manifest.apps.values().any(|app| app.preset.is_none()))
    {
        bail!("saved update plans do not support command imports; use sync or update");
    }
    let (create, saved) = match opts.plan.take() {
        Some(PlanRequest::Create(file)) => {
            opts.dry_run = true;
            (
                Some((file, crate::plan::Context::read(paths, active)?)),
                None,
            )
        }
        Some(PlanRequest::Apply(file)) => {
            let mut plan = crate::plan::Plan::load(&file, paths, active)?;
            opts.update = Some(std::mem::take(&mut plan.names));
            (None, Some(plan))
        }
        None => (None, None),
    };
    let temporary = opts.dry_run.then(tempfile::tempdir).transpose()?;
    let git = Git::new(
        temporary
            .as_ref()
            .map_or_else(|| paths.repos(), |t| t.path().join("repos")),
    );
    if let Some(saved) = &saved
        && !opts.dry_run
    {
        for (name, snapshot) in &saved.app_snapshots {
            let entry = saved
                .target
                .commands
                .get(name)
                .with_context(|| format!("saved plan missing lock entry for `{name}`"))?;
            snapshot.install(paths, name, entry)?;
        }
    }
    let mut engine = Engine {
        paths,
        active,
        opts: &opts,
        git: &git,
        saved: saved.as_ref(),
        planning: create.is_some(),
        manifest,
        old_lock: Lock::load(&paths.lock())?,
        lock: Lock::default(),
        snapshots: BTreeMap::new(),
        out: Report {
            dry_run: opts.dry_run,
            ..Report::default()
        },
    };
    let ok = engine.execute()?;
    let Engine {
        lock, snapshots, ..
    } = engine;
    if let Some((file, baseline)) = create {
        ensure!(
            ok,
            "update plan was not saved because some skills or links failed"
        );
        crate::plan::Plan::save(
            &file,
            paths,
            active,
            baseline,
            opts.update.unwrap_or_default(),
            (lock, snapshots),
            &git,
        )?;
        println!("Saved update plan: {}", paths.tilde(&file));
    }
    Ok(ok)
}

struct Engine<'a> {
    paths: &'a Paths,
    active: &'a Active,
    opts: &'a Options,
    git: &'a Git,
    saved: Option<&'a crate::plan::Plan>,
    planning: bool,
    manifest: Manifest,
    old_lock: Lock,
    lock: Lock,
    snapshots: crate::plan::Snapshots,
    out: Report,
}

impl<'a> Engine<'a> {
    fn planned(&self) -> Option<&'a Lock> {
        self.saved.map(|p| &p.target)
    }

    fn wants_update(&self, name: &str) -> bool {
        self.opts
            .update
            .as_ref()
            .is_some_and(|names| names.is_empty() || names.iter().any(|n| n == name))
    }

    fn execute(&mut self) -> Result<bool> {
        let repo_commits = self.discover_repositories()?;
        if self.opts.locked {
            crate::lock_check::validate(
                self.paths,
                self.active,
                &mut self.manifest,
                &self.old_lock,
            )?
            .finish()?;
        } else {
            crate::repositories::append(self.paths, &mut self.manifest, &self.lock.repositories)?;
        }
        self.sync_apps()?;
        let published: BTreeSet<String> = self
            .snapshots
            .keys()
            .chain(self.saved.into_iter().flat_map(|s| s.app_snapshots.keys()))
            .cloned()
            .collect();
        self.validate_update_targets()?;

        self.lock.version = self.old_lock.version;
        self.lock.skills = self
            .manifest
            .skills
            .iter()
            .filter(|s| !s.enabled(self.active))
            .filter_map(|s| Some((s.name.clone(), self.old_lock.skills.get(&s.name)?.clone())))
            .collect();

        let mut failed = self.sync_git_skills(&repo_commits)?;
        let unavailable = self.sync_command_skills(&mut failed)?;
        let failed_plugins = self.sync_plugins()?;

        if !self.opts.locked
            && (!self.lock.commands.is_empty()
                || self
                    .lock
                    .repositories
                    .values()
                    .any(|c| c.producer.is_some())
                || self.old_lock.version >= crate::lock::VERSION)
        {
            self.lock.version = crate::lock::VERSION;
        }
        self.lock.version = self.lock.version_for_plugins();
        for name in &failed {
            if let Some(entry) = self.old_lock.commands.get(name) {
                self.lock.commands.insert(name.clone(), entry.clone());
            }
            match self.old_lock.skills.get(name) {
                Some(old) => {
                    self.lock.skills.insert(name.clone(), old.clone());
                }
                None => {
                    self.lock.skills.remove(name);
                }
            }
        }

        let recorded = State::load(&self.paths.state())?;
        let desired = self.compute_desired_links(&recorded, &failed, &unavailable, &published);
        if self.opts.locked && self.lock != self.old_lock {
            bail!("skills.lock is out of date: run `skl sync` without --locked");
        }
        let state = reconcile(self.paths, &recorded, &desired, self.opts, &mut self.out)?;
        let installs = crate::plugins::apply(
            self.paths,
            &self.manifest.plugins,
            &self.lock.plugins,
            &failed_plugins,
            self.active,
            self.opts.dry_run,
        )?;
        for note in installs.notes {
            self.out.note(note);
        }
        for (name, err) in installs.errors {
            self.out.error(&name, &err);
        }
        for conflict in installs.conflicts {
            self.out.conflict(conflict);
        }
        self.out.plugins += installs.changed;

        if !self.opts.dry_run {
            if !self.opts.locked && (self.lock != self.old_lock || !self.paths.lock().exists()) {
                self.lock.save(&self.paths.lock())?;
            }
            state.save(&self.paths.state())?;
        }
        for path in garbage(self.paths, &self.lock, &state, &installs.state, &published)? {
            if self.opts.dry_run {
                self.out
                    .note(format!("would delete cached {}", self.paths.tilde(&path)));
            } else {
                delete_cached(self.paths, &path)
                    .with_context(|| format!("deleting cached {}", self.paths.tilde(&path)))?;
                self.out
                    .note(format!("deleted cached {}", self.paths.tilde(&path)));
            }
            self.out.deleted += 1;
        }
        Ok(self.out.finish(&self.manifest, self.active))
    }

    fn discover_repositories(&mut self) -> Result<BTreeMap<(String, Option<String>), String>> {
        let mut commits = BTreeMap::new();
        for (alias, group) in &self.manifest.repositories {
            if self.opts.locked || !group.enabled(self.active) {
                if let Some(old) = self.old_lock.repositories.get(alias) {
                    self.lock.repositories.insert(alias.clone(), old.clone());
                }
                continue;
            }
            if let Some(plan) = self.planned() {
                let coverage = plan
                    .repositories
                    .get(alias)
                    .context("plan missing wildcard coverage")?;
                self.lock
                    .repositories
                    .insert(alias.clone(), coverage.clone());
            } else {
                let (coverage, commit) = crate::repositories::discover(self.git, group)
                    .with_context(|| {
                        format!("discovering source `{alias}`; previous install preserved")
                    })?;
                commits.insert(
                    (
                        manifest::source_url(&coverage.source)?,
                        coverage.git_ref.clone(),
                    ),
                    commit,
                );
                self.lock.repositories.insert(alias.clone(), coverage);
            }
        }
        Ok(commits)
    }

    fn sync_apps(&mut self) -> Result<()> {
        let mut unavailable = BTreeSet::new();
        for alias in self.manifest.apps.keys().cloned().collect::<Vec<_>>() {
            if self.sync_one_app(&alias)? {
                unavailable.insert(alias);
            }
        }
        if !self.opts.locked {
            crate::export::append(
                self.paths,
                &mut self.manifest,
                &self.lock.commands,
                &unavailable,
            )?;
        }
        Ok(())
    }

    /// A missing app keeps its cache but contributes no links.
    fn sync_one_app(&mut self, alias: &str) -> Result<bool> {
        let app = self
            .manifest
            .apps
            .get(alias)
            .context("missing app source")?;
        let mut members: BTreeMap<_, _> = self
            .old_lock
            .commands
            .iter()
            .filter(|(_, entry)| entry.repository.as_deref() == Some(alias))
            .map(|(name, entry)| (name.clone(), entry.clone()))
            .collect();
        let old_coverage = self.old_lock.repositories.get(alias);
        if self.opts.locked {
            for (name, entry) in &members {
                if app.targets(name).enabled(self.active)
                    && !crate::export::stored(self.paths, name, entry)
                        .join("SKILL.md")
                        .is_file()
                {
                    bail!(
                        "source `{alias}` exports are not cached for this selection; run `skl sync` without --locked"
                    );
                }
            }
            self.lock.commands.extend(members);
            if let Some(coverage) = old_coverage {
                self.lock
                    .repositories
                    .insert(alias.to_owned(), coverage.clone());
            }
            return Ok(false);
        }
        if let Some(plan) = self.planned() {
            for (name, entry) in &plan.commands {
                if entry.repository.as_deref() == Some(alias) {
                    report_app_event(&mut self.out, alias, &members, name, entry);
                    self.lock.commands.insert(name.clone(), entry.clone());
                }
            }
            for name in members
                .keys()
                .filter(|n| !self.lock.commands.contains_key(*n))
            {
                self.out.event(EventKind::Removed, name, alias.to_owned());
            }
            if let Some(coverage) = plan.repositories.get(alias) {
                self.lock
                    .repositories
                    .insert(alias.to_owned(), coverage.clone());
            }
            return Ok(false);
        }
        let mut coverage = old_coverage.filter(|c| c.producer.is_some()).cloned();
        let mut unavailable = false;
        if app.enabled(self.active) {
            if app.is_empty() {
                return Ok(false);
            }
            let requested = self.opts.update.as_ref().is_none_or(|names| {
                names.is_empty()
                    || names.iter().any(|name| {
                        app.selects(name) && !self.manifest.skills.iter().any(|s| s.name == *name)
                    })
            });
            if requested && (self.planning || (self.opts.run_commands && !self.opts.dry_run)) {
                match export_app(
                    self.paths,
                    alias,
                    app,
                    &members,
                    &self.manifest,
                    self.opts,
                    self.planning.then_some(&mut self.snapshots),
                ) {
                    Ok(Some((entries, errors, next))) => {
                        for (name, entry) in &entries {
                            report_app_event(&mut self.out, alias, &members, name, entry);
                        }
                        for error in errors {
                            self.out.error(alias, &error);
                        }
                        members = entries;
                        coverage = next;
                    }
                    Ok(None) => {
                        self.out.note(format!("{alias}: app unavailable; skipping"));
                        unavailable = true;
                    }
                    Err(err) => self.out.error(alias, &format!("{err:#}")),
                }
            } else if requested && self.opts.dry_run {
                let suffix = if members.is_empty() {
                    ""
                } else {
                    "; cached snapshots it replaces would be deleted too"
                };
                self.out.note(format!(
                    "{alias}: would run `{}` and select its skills{suffix}",
                    app.producer.command.join(" ")
                ));
            } else if requested {
                self.out.note(format!(
                    "{alias}: app export requires an explicit sync or update"
                ));
            }
            if !unavailable {
                members.retain(|name, _| app.selects(name));
                if app.skills.is_some() {
                    coverage = None;
                }
            }
        }
        self.lock.commands.extend(members);
        if let Some(entry) = coverage {
            self.lock.repositories.insert(alias.to_owned(), entry);
        }
        Ok(unavailable)
    }

    fn validate_update_targets(&self) -> Result<()> {
        let Some(names) = &self.opts.update else {
            return Ok(());
        };
        for name in names {
            if let Some(plugin) = self.manifest.plugins.iter().find(|p| &p.name == name) {
                if !plugin.enabled(self.active) {
                    bail!("plugin `{name}` isn't enabled on this machine");
                }
                continue;
            }
            match self.manifest.skills.iter().find(|s| &s.name == name) {
                None => bail!("`{name}` isn't in the manifest"),
                Some(skill) if !manifest::matches_os(&skill.targets.os) => {
                    bail!("`{name}` is not enabled on {}", std::env::consts::OS)
                }
                Some(skill) if !skill.enabled(self.active) => {
                    bail!("`{name}` isn't in this machine's profiles")
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    fn sync_git_skills(
        &mut self,
        repo_commits: &BTreeMap<(String, Option<String>), String>,
    ) -> Result<BTreeSet<String>> {
        let mut skills = Vec::new();
        let mut refs = BTreeSet::new();
        let plan = self.planned();
        for skill in self
            .manifest
            .skills
            .iter()
            .filter(|s| s.enabled(self.active))
        {
            let Origin::Git(origin) = &skill.origin else {
                continue;
            };
            let name = &skill.name;
            let pinned = self
                .old_lock
                .skills
                .get(name)
                .filter(|old| !self.wants_update(name) && old.matches(origin));
            let reference = (origin.repo.url.clone(), origin.repo.git_ref.clone());
            if pinned.is_none() && plan.is_none() {
                refs.insert(reference.clone());
            }
            skills.push((name, origin, reference, pinned));
        }

        // Resolve each ref once, then share fetches even across different refs.
        let resolved = parallel(refs, |key| match repo_commits.get(key) {
            Some(commit) => Ok(commit.clone()),
            None => self
                .git
                .resolve(&key.0, key.1.as_deref())
                .map_err(|e| format!("{e:#}")),
        });
        let mut fetches = BTreeSet::new();
        let mut jobs = Vec::new();
        for (name, origin, reference, pinned) in skills {
            let commit = match (pinned, plan) {
                (Some(old), _) => Ok(old.commit.clone()),
                (None, Some(plan)) => plan
                    .skills
                    .get(name)
                    .map(|e| e.commit.clone())
                    .ok_or_else(|| format!("plan missing skill `{name}`")),
                (None, None) => resolved
                    .get(&reference)
                    .context("unresolved reference")?
                    .clone(),
            };
            let key = commit.map(|commit| CommitKey {
                url: reference.0,
                commit,
            });
            if let Ok(key) = &key
                && pinned.is_none_or(|old| {
                    !self
                        .paths
                        .store_dir(&key.url, &key.commit, &old.subdir)
                        .exists()
                })
            {
                fetches.insert(key.clone());
            }
            jobs.push((name, origin, key, pinned));
        }
        let fetched = parallel(fetches, |key| {
            self.git
                .ensure_commit(&key.url, &key.commit)
                .map_err(|e| format!("{e:#}"))
        });
        let mut failed = BTreeSet::new();
        let mut candidates = BTreeMap::new();
        let mut unpack = BTreeMap::<_, Vec<&String>>::new();
        for (name, origin, key, pinned) in jobs {
            let result = key.and_then(|key| {
                let entry = match pinned {
                    Some(old) => old.clone(),
                    None => locate(self.git, origin, &key, &fetched, &mut candidates, name)?,
                };
                Ok((key, entry))
            });
            match result {
                Ok((key, entry)) => {
                    report_git_change(
                        self.git,
                        name,
                        self.old_lock.skills.get(name),
                        &entry,
                        &key.url,
                        self.opts.patch,
                        &mut self.out,
                    );
                    if !self.opts.dry_run
                        && !self
                            .paths
                            .store_dir(&key.url, &key.commit, &entry.subdir)
                            .exists()
                    {
                        unpack
                            .entry((key, entry.subdir.clone()))
                            .or_default()
                            .push(name);
                    }
                    self.lock.skills.insert(name.clone(), entry);
                }
                Err(err) => {
                    self.out.error(name, &err);
                    failed.insert(name.clone());
                }
            }
        }
        for name in self.old_lock.skills.keys() {
            if !self.manifest.skills.iter().any(|s| &s.name == name) {
                self.out.event(EventKind::Removed, name, String::new());
            }
        }
        if let Some(plan) = plan {
            for (name, entry) in &self.lock.skills {
                if plan.skills.get(name) != Some(entry) {
                    bail!("update plan entry for `{name}` does not match the resolved skill");
                }
            }
        }
        unpack_skills(
            self.git,
            self.paths,
            &fetched,
            &unpack,
            &mut failed,
            &mut self.out,
        );
        Ok(failed)
    }

    fn sync_command_skills(&mut self, failed: &mut BTreeSet<String>) -> Result<BTreeSet<String>> {
        let mut unavailable = BTreeSet::new();
        for skill in &self.manifest.skills {
            let Origin::Command(origin) = &skill.origin else {
                continue;
            };
            let name = &skill.name;
            let old = self.old_lock.commands.get(name);
            if let Some(entry) = old {
                self.lock.commands.insert(name.clone(), entry.clone());
            }
            if !skill.enabled(self.active) {
                continue;
            }
            if self.opts.locked {
                let entry = old.context("validated command snapshot missing")?;
                let dir = crate::app::skill_dir(self.paths, name, entry);
                crate::export::Snapshot::capture(&dir)?
                    .verify(&entry.snapshot)
                    .with_context(|| format!("{name}: command snapshot is not cached or valid"))?;
                continue;
            }
            if self.opts.dry_run || !self.opts.run_commands {
                self.out.note(format!(
                    "{name}: command import requires an explicit sync or update without --dry-run{}",
                    if self.opts.dry_run && old.is_some() {
                        "; a changed export would delete the cached snapshot"
                    } else {
                        ""
                    }
                ));
                failed.insert(name.clone());
                continue;
            }
            if self.opts.update.is_some() && !self.wants_update(name) {
                if old.is_none() {
                    failed.insert(name.clone());
                }
                continue;
            }
            match import_command_skill(
                self.paths,
                name,
                origin,
                old,
                self.opts.patch,
                &mut self.out,
            ) {
                Ok(Some(entry)) => {
                    self.lock.commands.insert(name.clone(), entry);
                }
                Ok(None) => {
                    self.out.note(format!("{name}: app unavailable; skipping"));
                    unavailable.insert(name.clone());
                }
                Err(err) => {
                    self.out.error(name, &format!("{err:#}"));
                    failed.insert(name.clone());
                }
            }
        }
        Ok(unavailable)
    }

    fn sync_plugins(&mut self) -> Result<BTreeSet<String>> {
        let mut failed_plugins = BTreeSet::new();
        for plugin in &self.manifest.plugins {
            let name = &plugin.name;
            let previous = self.old_lock.plugins.get(name);
            // A disabled or failed plugin keeps its old pin.
            if let Some(entry) = previous {
                self.lock.plugins.insert(name.clone(), entry.clone());
            }
            if !plugin.enabled(self.active) {
                continue;
            }
            let pinned = previous.filter(|e| !self.wants_update(name) && e.same_source(plugin));
            let unpack = |entry: &LockedPlugin, dir: &str| {
                plugins::ensure_unpacked(self.paths, self.git, plugin, &entry.commit, dir)
            };
            if let Some(entry) = pinned.filter(|e| e.matches(plugin)) {
                if !self.opts.dry_run {
                    for dir in entry.subdirs.values() {
                        if let Err(err) = unpack(entry, dir) {
                            self.out.error(name, &format!("{err:#}"));
                            failed_plugins.insert(name.clone());
                        }
                    }
                }
                continue;
            }
            if self.opts.locked {
                bail!(
                    "skills.lock is out of date for plugin `{name}`: run `skl sync` without --locked"
                );
            }
            let commit = self
                .planned()
                .and_then(|p| p.plugins.get(name))
                .or(pinned)
                .map(|e| e.commit.as_str());
            let resolved = plugins::resolve(self.git, plugin, commit).and_then(|entry| {
                if !self.opts.dry_run {
                    for dir in entry.subdirs.values() {
                        unpack(&entry, dir)?;
                    }
                }
                Ok(entry)
            });
            match resolved {
                Ok(entry) => {
                    let new = short_sha(&entry.commit);
                    match previous {
                        None => self.out.event(
                            EventKind::Added,
                            name,
                            format!("plugin {} @ {new}", plugin.repo.source),
                        ),
                        Some(old) if old.commit != entry.commit => {
                            self.plugin_diffs(plugin, old, &entry);
                            self.out.event(
                                EventKind::Moved,
                                name,
                                format!("plugin {} → {new}", short_sha(&old.commit)),
                            );
                        }
                        Some(_) => {}
                    }
                    self.lock.plugins.insert(name.clone(), entry);
                }
                Err(err) => {
                    self.out.error(name, &format!("{err:#}"));
                    failed_plugins.insert(name.clone());
                }
            }
        }
        for name in self.old_lock.plugins.keys() {
            if !self.manifest.plugins.iter().any(|p| &p.name == name) {
                self.out.event(EventKind::Removed, name, "plugin".into());
            }
        }
        if let Some(plan) = self.planned() {
            for (name, entry) in &self.lock.plugins {
                if !failed_plugins.contains(name) && plan.plugins.get(name) != Some(entry) {
                    bail!(
                        "update plan entry for plugin `{name}` does not match the resolved plugin"
                    );
                }
            }
        }
        Ok(failed_plugins)
    }

    fn plugin_diffs(&self, plugin: &Plugin, old: &LockedPlugin, entry: &LockedPlugin) {
        let Ok(repo) = self.git.ensure_commit(&plugin.repo.url, &old.commit) else {
            return;
        };
        let mut seen = BTreeSet::new();
        for dir in entry.subdirs.values().filter(|d| seen.insert(*d)) {
            if let Ok(text) = self.git.diff(
                &repo,
                &tree_spec(&old.commit, dir),
                &tree_spec(&entry.commit, dir),
                self.opts.patch,
            ) && !text.trim().is_empty()
            {
                self.out.block(&text);
            }
        }
    }

    fn compute_desired_links(
        &mut self,
        recorded: &BTreeMap<PathBuf, PathBuf>,
        failed: &BTreeSet<String>,
        unavailable: &BTreeSet<String>,
        published: &BTreeSet<String>,
    ) -> BTreeMap<PathBuf, PathBuf> {
        let mut desired = BTreeMap::new();
        for skill in self
            .manifest
            .skills
            .iter()
            .filter(|s| s.enabled(self.active))
        {
            let name = &skill.name;
            if unavailable.contains(name) {
                continue;
            }
            let links = || {
                skill
                    .targets
                    .agents
                    .iter()
                    .map(|agent| agent.dir.join(name))
            };
            let keep = |link: PathBuf| recorded.get(&link).map(|target| (link, target.clone()));
            if failed.contains(name) {
                desired.extend(links().filter_map(keep));
                continue;
            }
            let snapshot = || {
                self.lock
                    .commands
                    .get(name)
                    .map(|e| crate::app::skill_dir(self.paths, name, e))
            };
            let target = match &skill.origin {
                Origin::App(_) if published.contains(name) => snapshot(),
                Origin::Command(_) => snapshot(),
                Origin::OptionalLocal(dir)
                    if fs::metadata(dir).is_err_and(|e| e.kind() == ErrorKind::NotFound) =>
                {
                    self.out
                        .note(format!("{}: app path unavailable; skipping", skill.name));
                    continue;
                }
                Origin::Git(origin) => self
                    .lock
                    .skills
                    .get(name)
                    .map(|e| self.paths.store_dir(&origin.repo.url, &e.commit, &e.subdir)),
                Origin::Local(dir) | Origin::OptionalLocal(dir) | Origin::App(dir) => {
                    if !dir.join("SKILL.md").is_file() {
                        if (self.opts.dry_run || !self.opts.run_commands)
                            && self.manifest.apps.values().any(|a| a.selects(&skill.name))
                            && dir.starts_with(self.paths.store().join("commands"))
                        {
                            continue;
                        }
                        self.out.error(
                            &skill.name,
                            &format!("{} has no SKILL.md", self.paths.tilde(dir)),
                        );
                        desired.extend(links().filter_map(keep));
                        continue;
                    }
                    Some(dir.clone())
                }
            };
            if let Some(target) = target {
                desired.extend(
                    links()
                        .filter(|l| *l != target)
                        .map(|l| (l, target.clone())),
                );
            }
        }
        desired
    }
}

type AppExport = (
    BTreeMap<String, CommandSkill>,
    Vec<String>,
    Option<Coverage>,
);

fn export_app(
    paths: &Paths,
    alias: &str,
    app: &crate::export::App,
    members: &BTreeMap<String, CommandSkill>,
    manifest: &Manifest,
    opts: &Options,
    snapshots: Option<&mut crate::plan::Snapshots>,
) -> Result<Option<AppExport>> {
    let Some(export) = crate::export::Export::run(app)? else {
        return Ok(None);
    };
    let staging = snapshots.is_some().then(tempfile::tempdir).transpose()?;
    let mut install_paths = paths.clone();
    if let Some(stage) = &staging {
        install_paths.data = stage.path().to_owned();
    }
    let (entries, errors) = export.install(
        &install_paths,
        alias,
        app,
        members,
        manifest,
        opts.update.as_ref(),
    )?;
    if let Some(snapshots) = snapshots {
        for (name, entry) in &entries {
            let staged = crate::app::skill_dir(&install_paths, name, entry);
            let source = if staged.exists() {
                staged
            } else {
                crate::export::stored(paths, name, entry)
            };
            snapshots.insert(name.clone(), crate::export::Snapshot::capture(&source)?);
        }
    }
    let coverage = app
        .skills
        .is_none()
        .then(|| export.coverage(app))
        .transpose()?;
    Ok(Some((entries, errors, coverage)))
}

fn report_app_event(
    out: &mut Report,
    alias: &str,
    members: &BTreeMap<String, CommandSkill>,
    name: &str,
    entry: &CommandSkill,
) {
    if members.get(name) != Some(entry) {
        let version = entry.snapshot.version.replace('\n', " / ");
        let kind = if members.contains_key(name) {
            EventKind::Moved
        } else {
            EventKind::Added
        };
        out.event(
            kind,
            name,
            format!("{alias} {version}").trim_end().to_owned(),
        );
    }
}

fn report_git_change(
    git: &Git,
    name: &str,
    previous: Option<&LockedSkill>,
    entry: &LockedSkill,
    url: &str,
    patch: bool,
    out: &mut Report,
) {
    let commit = short_sha(&entry.commit);
    let detail = || format!("{} @ {commit}", entry.source);
    let Some(old) = previous else {
        return out.event(EventKind::Added, name, detail());
    };
    if old == entry {
        return;
    }
    let (kind, mut head) = if old.commit == entry.commit {
        (EventKind::Updated, detail())
    } else {
        (
            EventKind::Moved,
            format!("{} → {commit}", short_sha(&old.commit)),
        )
    };
    let diff = describe_change(git, old, entry, url, patch);
    if diff.as_ref().is_ok_and(|text| text.trim().is_empty()) {
        head.push_str(" (its files didn't change)");
    }
    out.event(kind, name, head);
    match diff {
        Ok(text) => out.block(&text),
        Err(err) => out.note(format!("couldn't show what changed: {err:#}")),
    }
}

fn import_command_skill(
    paths: &Paths,
    name: &str,
    origin: &manifest::CommandOrigin,
    old: Option<&CommandSkill>,
    patch: bool,
    out: &mut Report,
) -> Result<Option<CommandSkill>> {
    let Some((entry, snapshot)) = crate::app::import(origin)? else {
        return Ok(None);
    };
    let previous = old.map(|e| crate::app::skill_dir(paths, name, e));
    let diff = (old != Some(&entry))
        .then(|| snapshot.diff(previous.as_deref().filter(|p| p.is_dir()), false, patch))
        .transpose()?;
    snapshot.install_at(&crate::app::skill_dir(paths, name, &entry), &entry.snapshot)?;
    if let Some(diff) = diff {
        let kind = if old.is_some() {
            EventKind::Updated
        } else {
            EventKind::Added
        };
        out.event(kind, name, format!("command {}", entry.snapshot.version));
        out.block(&diff);
    }
    Ok(Some(entry))
}

pub(crate) fn describe_change(
    git: &Git,
    old: &LockedSkill,
    new: &LockedSkill,
    url: &str,
    patch: bool,
) -> Result<String> {
    if old.source != new.source {
        return Ok(format!("moved from {}", old.source));
    }
    let repo = git.ensure_commit(url, &old.commit)?;
    git.diff(
        &repo,
        &tree_spec(&old.commit, &old.subdir),
        &tree_spec(&new.commit, &new.subdir),
        patch,
    )
}

fn locate(
    git: &Git,
    origin: &GitOrigin,
    key: &CommitKey,
    fetched: &BTreeMap<CommitKey, Result<PathBuf, String>>,
    cache: &mut BTreeMap<CommitKey, Vec<git::Candidate>>,
    name: &str,
) -> Result<LockedSkill, String> {
    let repo = fetched
        .get(key)
        .cloned()
        .unwrap_or_else(|| Err("commit was not fetched".into()))?;
    let candidates = match cache.entry(key.clone()) {
        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::btree_map::Entry::Vacant(slot) => slot.insert(
            git.candidates(&repo, &key.commit)
                .map_err(|e| format!("{e:#}"))?,
        ),
    };
    let candidates: Vec<_> = candidates
        .iter()
        .filter(|c| git::within(&c.subdir, origin.scope.as_deref()))
        .cloned()
        .collect();
    let under = match &origin.scope {
        Some(scope) => format!(" under `{scope}`"),
        None => String::new(),
    };

    let subdir = if let Some(dir) = &origin.subdir {
        if git
            .candidates_in(&repo, &key.commit, Some(dir))
            .map_err(|e| format!("{e:#}"))?
            .is_empty()
        {
            return Err(format!("{} has no SKILL.md in `{dir}`", origin.repo.source));
        }
        dir.clone()
    } else {
        match git::matching(&candidates, name).as_slice() {
            [one] => one.subdir.clone(),
            [] if candidates.is_empty() => {
                return Err(format!("{} has no SKILL.md{under}", origin.repo.source));
            }
            [] => {
                let names: Vec<_> = candidates.iter().map(|c| c.name.as_str()).collect();
                return Err(format!(
                    "{} has no skill named `{name}`{under}; it has {}",
                    origin.repo.source,
                    names.join(", ")
                ));
            }
            matches => {
                let dirs: Vec<_> = matches.iter().map(|c| c.subdir.as_str()).collect();
                return Err(format!(
                    "several skills in {} match `{name}` ({}): set `subdir` to the skill's directory, or set `subdir` on its declared source to one of {}",
                    origin.repo.source,
                    dirs.join(", "),
                    git::parents(&dirs).join(", ")
                ));
            }
        }
    };
    Ok(LockedSkill {
        source: origin.repo.source.clone(),
        git_ref: origin.repo.git_ref.clone(),
        commit: key.commit.clone(),
        subdir,
    })
}

pub(crate) fn store_name(subdir: &str) -> String {
    if subdir.is_empty() {
        return "@root".into();
    }
    subdir
        .replace('%', "%25")
        .replace('@', "%40")
        .replace('/', "%2F")
}

fn unpack_skills(
    git: &Git,
    paths: &Paths,
    fetched: &BTreeMap<CommitKey, Result<PathBuf, String>>,
    unpack: &BTreeMap<(CommitKey, String), Vec<&String>>,
    failed: &mut BTreeSet<String>,
    out: &mut Report,
) {
    let results = parallel(unpack.keys(), |(key, subdir)| {
        let CommitKey { url, commit } = key;
        let repo = match fetched.get(key) {
            Some(result) => result.clone()?,
            None => git
                .ensure_commit(url, commit)
                .map_err(|e| format!("{e:#}"))?,
        };
        unpack_skill(
            git,
            &repo,
            commit,
            subdir,
            &paths.store_dir(url, commit, subdir),
        )
        .map_err(|e| format!("{e:#}"))
    });
    for (key, names) in unpack {
        if let Some(Err(err)) = results.get(key) {
            for &name in names {
                out.error(name, err);
                failed.insert(name.clone());
            }
        }
    }
}

fn unpack_skill(git: &Git, repo: &Path, commit: &str, subdir: &str, dest: &Path) -> Result<()> {
    unpack_tree(git, repo, commit, subdir, dest, |tmp| {
        let skill = tmp.join("SKILL.md");
        if !fs::symlink_metadata(&skill).is_ok_and(|m| m.is_file()) || fs::read(&skill).is_err() {
            bail!("SKILL.md at {} is not a readable file", short_sha(commit));
        }
        Ok(())
    })
}

pub(crate) fn unpack_tree(
    git: &Git,
    repo: &Path,
    commit: &str,
    subdir: &str,
    dest: &Path,
    check: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let parent = dest.parent().context("store path has no parent")?;
    fs::create_dir_all(parent)?;
    let name = dest
        .file_name()
        .context("store path has no name")?
        .to_string_lossy();
    let tmp = parent.join(format!(".{name}.tmp-{}", std::process::id()));
    if tmp.exists() {
        fs::remove_dir_all(&tmp)?;
    }
    let result = git.export(repo, commit, subdir, &tmp).and_then(|()| {
        check(&tmp)?;
        Ok(fs::rename(&tmp, dest)?)
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    result
}

pub fn owned_links(paths: &Paths) -> Result<BTreeMap<PathBuf, PathBuf>> {
    State::load(&paths.state())
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default, rename = "link")]
    links: Vec<LinkRecord>,
}

#[derive(Clone, Serialize, Deserialize)]
struct LinkRecord {
    path: PathBuf,
    target: PathBuf,
}

impl State {
    fn load(path: &Path) -> Result<BTreeMap<PathBuf, PathBuf>> {
        let Some(text) = read_optional(path)? else {
            return Ok(BTreeMap::new());
        };
        let state: Self =
            toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
        Ok(state
            .links
            .into_iter()
            .map(|l| (l.path, l.target))
            .collect())
    }

    fn save(&self, path: &Path) -> Result<()> {
        crate::write_atomic(path, toml::to_string(self)?.as_bytes())
    }
}

enum LinkAction {
    Keep { owned: bool },
    Create,
    Repoint,
    Force,
    Conflict,
}

fn reconcile(
    paths: &Paths,
    recorded: &BTreeMap<PathBuf, PathBuf>,
    desired: &BTreeMap<PathBuf, PathBuf>,
    opts: &Options,
    out: &mut Report,
) -> Result<State> {
    let owned = |path: &Path, current: &Path| recorded.get(path).is_some_and(|t| t == current);
    let mut plan = Vec::with_capacity(desired.len());
    let mut state = State::default();
    let mut intent = recorded.clone();
    for (path, target) in desired {
        let action = match fs::symlink_metadata(path) {
            Err(err) if err.kind() == ErrorKind::NotFound => LinkAction::Create,
            Err(err) => return Err(err).with_context(|| format!("checking {}", path.display())),
            Ok(meta) => {
                let current = meta
                    .is_symlink()
                    .then(|| fs::read_link(path).ok())
                    .flatten();
                match current.as_deref() {
                    Some(t) if t == target => LinkAction::Keep {
                        owned: owned(path, t),
                    },
                    Some(t) if owned(path, t) => LinkAction::Repoint,
                    _ if opts.force => LinkAction::Force,
                    _ => LinkAction::Conflict,
                }
            }
        };
        if !matches!(
            action,
            LinkAction::Conflict | LinkAction::Keep { owned: false }
        ) {
            state.links.push(LinkRecord {
                path: path.clone(),
                target: target.clone(),
            });
            intent.insert(path.clone(), target.clone());
        }
        plan.push((path, target, action));
    }
    // Persist intent before publishing links. Keep stale records until removal succeeds.
    if !opts.dry_run {
        State {
            links: intent
                .into_iter()
                .map(|(path, target)| LinkRecord { path, target })
                .collect(),
        }
        .save(&paths.state())?;
    }
    for (path, target) in recorded.iter().filter(|(p, _)| !desired.contains_key(*p)) {
        if fs::read_link(path).is_ok_and(|current| current == *target) {
            if !opts.dry_run {
                fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
            }
            out.unlinked += 1;
        }
    }
    apply_link_plan(paths, plan, opts.dry_run, out)?;
    Ok(state)
}

fn apply_link_plan(
    paths: &Paths,
    plan: Vec<(&PathBuf, &PathBuf, LinkAction)>,
    dry_run: bool,
    out: &mut Report,
) -> Result<()> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut moved = 0_usize;
    for (path, target, action) in plan {
        match action {
            LinkAction::Keep { .. } => {}
            LinkAction::Create => {
                if !dry_run {
                    fs::create_dir_all(path.parent().context("link path has no parent")?)?;
                    symlink(target, path).with_context(|| format!("linking {}", path.display()))?;
                }
                out.linked += 1;
            }
            LinkAction::Repoint => {
                if !dry_run {
                    fs::remove_file(path)?;
                    symlink(target, path).with_context(|| format!("linking {}", path.display()))?;
                }
                out.relinked += 1;
            }
            LinkAction::Force => {
                moved += 1;
                let slot = paths
                    .backups()
                    .join(format!("{stamp}-{}-{moved}", std::process::id()));
                let backup = slot.join(path.file_name().context("link path has no name")?);
                if !dry_run {
                    fs::create_dir_all(paths.backups())?;
                    fs::create_dir(&slot)
                        .with_context(|| format!("creating backup {}", slot.display()))?;
                    fs::write(slot.join("ORIGINAL_PATH"), format!("{}\n", path.display()))?;
                    fs::rename(path, &backup).with_context(|| {
                        format!("moving {} to {}", path.display(), backup.display())
                    })?;
                    symlink(target, path).with_context(|| format!("linking {}", path.display()))?;
                }
                out.note(format!(
                    "moved {} to {}",
                    paths.tilde(path),
                    paths.tilde(&backup)
                ));
                out.linked += 1;
            }
            LinkAction::Conflict => out.conflict(format!(
                "{} already exists and skl didn't create it: move it, or rerun with --force to back it up",
                paths.tilde(path)
            )),
        }
    }
    Ok(())
}

fn garbage(
    paths: &Paths,
    lock: &Lock,
    state: &State,
    plugins: &crate::plugins::State,
    published: &BTreeSet<String>,
) -> Result<Vec<PathBuf>> {
    let store = paths.store();
    let mut live: BTreeSet<(String, String)> = lock
        .skills
        .values()
        .filter_map(|l| {
            let url = manifest::source_url(&l.source).ok()?;
            Some((git::cache_key(&url), l.commit.clone()))
        })
        .collect();
    for (name, entry) in &lock.commands {
        live.insert(("commands".into(), entry.snapshot.digest.clone()));
        if !published.contains(name)
            && crate::export::stored(paths, name, entry).starts_with(store.join("xcode"))
        {
            live.insert(("xcode".into(), entry.snapshot.digest.clone()));
        }
    }
    live.extend(
        state
            .links
            .iter()
            .filter_map(|l| paths.store_live_key(&l.target)),
    );
    live.extend(crate::plugins::live(paths, &lock.plugins, plugins)?);
    let mut keys: BTreeSet<String> = live.iter().map(|(key, _)| key.clone()).collect();
    keys.extend(lock.repositories.values().filter_map(|coverage| {
        manifest::source_url(&coverage.source)
            .ok()
            .map(|url| git::cache_key(&url))
    }));

    let mut unused = Vec::new();
    for repo in read_dirs(&store)? {
        let key = file_name(&repo);
        if fs::read_dir(&repo)?.next().is_none() {
            unused.push(repo);
            continue;
        }
        unused.extend(
            read_dirs(&repo)?
                .into_iter()
                .filter(|commit| !live.contains(&(key.clone(), file_name(commit)))),
        );
    }
    unused.extend(
        read_dirs(&paths.repos())?
            .into_iter()
            .filter(|repo| !keys.contains(file_name(repo).trim_end_matches(".git"))),
    );
    unused.sort();
    Ok(unused)
}

fn delete_cached(paths: &Paths, path: &Path) -> Result<()> {
    fs::remove_dir_all(path)?;
    let parent = path.parent().context("cached content has no parent")?;
    if parent.parent() == Some(&paths.store()) && fs::read_dir(parent)?.next().is_none() {
        fs::remove_dir(parent)?;
    }
    Ok(())
}

fn read_dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    match fs::read_dir(dir) {
        Ok(entries) => Ok(entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && !p.is_symlink())
            .collect()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err.into()),
    }
}

#[derive(Clone, Copy)]
enum EventKind {
    Added,
    Updated,
    Moved,
    Removed,
}

#[derive(Default)]
struct Report {
    dry_run: bool,
    added: usize,
    updated: usize,
    removed: usize,
    linked: usize,
    relinked: usize,
    unlinked: usize,
    plugins: usize,
    deleted: usize,
    problems: usize,
}

impl Report {
    fn event(&mut self, kind: EventKind, name: &str, detail: String) {
        let (mark, count) = match kind {
            EventKind::Added => ('+', &mut self.added),
            EventKind::Removed => ('-', &mut self.removed),
            EventKind::Updated => ('~', &mut self.updated),
            EventKind::Moved => ('↑', &mut self.updated),
        };
        *count += 1;
        println!("{}", format!("{mark} {name:<32} {detail}").trim_end());
    }

    fn note(&self, message: String) {
        println!("  {message}");
    }

    fn block(&self, text: &str) {
        for line in text.trim_end().lines() {
            println!("{}", format!("    {line}").trim_end());
        }
    }

    fn error(&mut self, name: &str, message: &str) {
        self.problems += 1;
        eprintln!("! {name}: {message}");
    }

    fn conflict(&mut self, message: String) {
        self.problems += 1;
        eprintln!("! {message}");
    }

    fn finish(&self, manifest: &Manifest, active: &Active) -> bool {
        let total = manifest.skills.iter().filter(|s| s.enabled(active)).count();
        let plugins = manifest
            .plugins
            .iter()
            .filter(|p| p.enabled(active))
            .count();
        let excluded = manifest.skills.len() + manifest.plugins.len() - total - plugins;
        let parts: Vec<String> = [
            (self.added, "added"),
            (self.updated, "updated"),
            (self.removed, "removed"),
            (self.linked, "links created"),
            (self.relinked, "links repointed"),
            (self.unlinked, "links removed"),
            (self.plugins, "plugin installs changed"),
            (self.deleted, "cached folders deleted"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, label)| format!("{count} {label}"))
        .collect();
        let mut skills = format!("{total} {}", if total == 1 { "skill" } else { "skills" });
        if plugins > 0 {
            let noun = if plugins == 1 { "plugin" } else { "plugins" };
            skills = format!("{skills}, {plugins} {noun}");
        }
        if excluded > 0 {
            skills.push_str(&format!(" enabled, {excluded} excluded by OS or profile"));
        }
        if parts.is_empty() && self.problems == 0 {
            println!("Up to date: {skills}");
        } else {
            let lead = if self.dry_run {
                "Would apply"
            } else {
                "Synced"
            };
            let changes = if parts.is_empty() {
                "no changes".to_string()
            } else {
                parts.join(", ")
            };
            println!("{lead}: {changes} ({skills})");
        }
        if self.problems > 0 {
            eprintln!(
                "{} problem{} need attention",
                self.problems,
                if self.problems == 1 { "" } else { "s" }
            );
        }
        self.problems == 0
    }
}

/// Run independent work with at most eight workers. Keep each result with its key.
fn parallel<T: Ord + Send, R: Send>(
    items: impl IntoIterator<Item = T, IntoIter: Send>,
    f: impl Fn(&T) -> R + Sync,
) -> BTreeMap<T, R> {
    let mut items = items.into_iter();
    let workers = items.size_hint().1.unwrap_or(8).min(8);
    let tasks = Mutex::new(&mut items);
    let results = Mutex::new(BTreeMap::new());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let item = tasks.lock().unwrap_or_else(PoisonError::into_inner).next();
                    let Some(key) = item else { break };
                    let result = f(&key);
                    results
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(key, result);
                }
            });
        }
    });
    results.into_inner().unwrap_or_else(PoisonError::into_inner)
}
