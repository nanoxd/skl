use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::git::{self, Git};
use crate::lock::{CommandSkill, Lock, LockedSkill};
use crate::manifest::{self, GitOrigin, Origin, Skill};
use crate::paths::Paths;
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
    pub plan: Option<PathBuf>,
    pub apply_plan: Option<PathBuf>,
}

/// Brings the lock, the store and every agent's links in line with the manifest.
/// Returns false when some skill or link couldn't be put in place.
pub fn run(paths: &Paths, active: &Active, opts: &Options) -> Result<bool> {
    if opts.plan.is_some() || opts.apply_plan.is_some() {
        let manifest = manifest::load(paths)?;
        // Arbitrary commands cannot promise a side-effect-free preview. Built-in
        // apps such as Xcode run only their known export.
        if manifest
            .skills
            .iter()
            .any(|s| matches!(s.origin, Origin::Command(_)))
            || manifest.apps.values().any(|app| app.preset.is_none())
        {
            bail!("saved update plans do not support command imports; use sync or update");
        }
    }
    let temporary = (opts.dry_run || opts.plan.is_some())
        .then(tempfile::tempdir)
        .transpose()?;
    let git = Git::new(
        temporary
            .as_ref()
            .map_or_else(|| paths.repos(), |t| t.path().join("repos")),
    );
    let baseline = opts
        .plan
        .as_ref()
        .map(|_| crate::plan::Context::read(paths, active))
        .transpose()?;
    let saved = opts
        .apply_plan
        .as_ref()
        .map(|file| crate::plan::Plan::load(file, paths, active))
        .transpose()?;
    let options = Options {
        dry_run: opts.dry_run || opts.plan.is_some(),
        run_commands: opts.run_commands,
        force: opts.force,
        locked: opts.locked,
        patch: opts.patch,
        update: saved
            .as_ref()
            .map(|p| p.names.clone())
            .or_else(|| opts.update.clone()),
        ..Default::default()
    };
    let mut snapshots = BTreeMap::new();
    if let Some(saved) = &saved
        && !options.dry_run
    {
        for (name, snapshot) in &saved.app_snapshots {
            snapshot.install(paths, name, &saved.target.commands[name])?;
        }
    }
    let (ok, lock) = run_inner(
        paths,
        active,
        &options,
        &git,
        saved.as_ref(),
        opts.plan.is_some(),
        &mut snapshots,
    )?;
    if let Some(file) = &opts.plan {
        if !ok {
            bail!("update plan was not saved because some skills or links failed");
        }
        crate::plan::Plan::save(
            file,
            paths,
            active,
            baseline.expect("planning captured a baseline"),
            options.update.unwrap_or_default(),
            (lock, snapshots),
            &git,
        )?;
        println!("Saved update plan: {}", paths.tilde(file));
    }
    Ok(ok)
}

fn run_inner(
    paths: &Paths,
    active: &Active,
    opts: &Options,
    git: &Git,
    saved: Option<&crate::plan::Plan>,
    planning: bool,
    snapshots: &mut crate::plan::Snapshots,
) -> Result<(bool, Lock)> {
    let embedded = saved.map(|p| &p.app_snapshots);
    let planned = saved.map(|p| &p.target);
    let mut manifest = manifest::load(paths)?;
    let old_lock = Lock::load(&paths.lock())?;
    let mut out = Report::new(opts.dry_run);

    // Discover before changing lock/store/links. Any failed or ambiguous group
    // aborts the run, preserving the entire previous installation.
    let mut repository_entries = BTreeMap::new();
    let mut repository_commits = BTreeMap::new();
    for (alias, group) in &manifest.repositories {
        let options = group.skill(alias, &manifest.agents, paths)?;
        if opts.locked || !options.enabled(active) {
            if let Some(old) = old_lock.repositories.get(alias) {
                repository_entries.insert(alias.clone(), old.clone());
            }
            continue;
        }
        if let Some(plan) = planned {
            let coverage = plan
                .repositories
                .get(alias)
                .context("plan missing wildcard coverage")?;
            repository_entries.insert(alias.clone(), coverage.clone());
        } else {
            let (coverage, commit) =
                crate::repositories::discover(git, group, &manifest.agents, paths).with_context(
                    || format!("discovering source `{alias}`; previous install preserved"),
                )?;
            repository_commits.insert(
                (
                    manifest::source_url(&coverage.source)?,
                    coverage.git_ref.clone(),
                ),
                commit,
            );
            repository_entries.insert(alias.clone(), coverage);
        }
    }
    if opts.locked {
        crate::lock_check::validate(paths, active, &mut manifest, &old_lock)?.finish()?;
    } else {
        crate::repositories::append(paths, &mut manifest, &repository_entries)?;
    }

    // App sources export before anything changes. A failed export keeps each
    // member's previous snapshot, and a missing app skips its members.
    let mut app_entries = BTreeMap::new();
    let mut unavailable_apps = BTreeSet::new();
    let explicit: BTreeSet<String> = manifest.skills.iter().map(|s| s.name.clone()).collect();
    for (alias, app) in &manifest.apps {
        let members: BTreeMap<String, CommandSkill> = old_lock
            .commands
            .iter()
            .filter(|(_, entry)| entry.repository.as_deref() == Some(alias.as_str()))
            .map(|(name, entry)| (name.clone(), entry.clone()))
            .collect();
        if opts.locked {
            // The shared validator has already checked selection and provenance.
            // Only an install needs the active members' local snapshots.
            for (name, entry) in &members {
                if app.targets(name).enabled(active)
                    && !crate::export::stored(paths, name, entry)
                        .join("SKILL.md")
                        .is_file()
                {
                    bail!(
                        "source `{alias}` exports are not cached for this selection; run `skl sync` without --locked"
                    );
                }
            }
            app_entries.extend(members);
            if let Some(coverage) = old_lock.repositories.get(alias) {
                repository_entries.insert(alias.clone(), coverage.clone());
            }
            continue;
        }
        let selected: BTreeMap<String, CommandSkill> = members
            .iter()
            .filter(|(name, _)| app.selects(name))
            .map(|(name, entry)| (name.clone(), entry.clone()))
            .collect();
        let old_coverage = old_lock
            .repositories
            .get(alias)
            .filter(|c| c.producer.is_some())
            .cloned();
        let keep_coverage = |entries: &mut BTreeMap<String, Coverage>| {
            if app.skills.is_none()
                && let Some(coverage) = &old_coverage
            {
                entries.insert(alias.clone(), coverage.clone());
            }
        };
        let requested = opts.update.as_ref().is_none_or(|names| {
            names.is_empty()
                || names
                    .iter()
                    .any(|name| !explicit.contains(name) && app.selects(name))
        });
        let event = |out: &mut Report, name: &str, entry: &CommandSkill| {
            if members.get(name) != Some(entry) {
                let version = entry.snapshot.version.replace('\n', " / ");
                out.event(
                    if members.contains_key(name) {
                        '↑'
                    } else {
                        '+'
                    },
                    name,
                    format!("{alias} {version}").trim_end().to_owned(),
                );
            }
        };
        if let Some(plan) = planned {
            for (name, entry) in &plan.commands {
                if entry.repository.as_deref() == Some(alias.as_str()) {
                    event(&mut out, name, entry);
                    app_entries.insert(name.clone(), entry.clone());
                }
            }
            for name in members.keys().filter(|n| !app_entries.contains_key(*n)) {
                out.event('-', name, alias.clone());
            }
            if let Some(coverage) = plan.repositories.get(alias) {
                repository_entries.insert(alias.clone(), coverage.clone());
            }
        } else if !app.enabled(active) {
            app_entries.extend(members.clone());
            if let Some(coverage) = &old_coverage {
                repository_entries.insert(alias.clone(), coverage.clone());
            }
        } else if app.is_empty() {
            continue;
        } else if !requested {
            app_entries.extend(selected);
            keep_coverage(&mut repository_entries);
        } else if opts.dry_run && !planning {
            out.note(format!(
                "{alias}: would run `{}` and select its skills{}",
                app.producer.command.join(" "),
                if members.is_empty() {
                    ""
                } else {
                    "; cached snapshots it replaces would be deleted too"
                }
            ));
            app_entries.extend(selected);
            keep_coverage(&mut repository_entries);
        } else if !opts.run_commands && !planning {
            // Like command imports, exports wait for an explicit sync or update.
            out.note(format!(
                "{alias}: app export requires an explicit sync or update"
            ));
            app_entries.extend(selected);
            keep_coverage(&mut repository_entries);
        } else {
            let result = crate::export::Export::run(app).and_then(|export| {
                let Some(export) = export else {
                    return Ok(None);
                };
                let staging = planning.then(tempfile::tempdir).transpose()?;
                let mut install_paths = paths.clone();
                if let Some(stage) = &staging {
                    install_paths.data = stage.path().to_owned();
                }
                let (entries, errors) = export.install(
                    &install_paths,
                    alias,
                    app,
                    &members,
                    &manifest,
                    opts.update.as_ref(),
                )?;
                if planning {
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
            });
            match result {
                Ok(Some((entries, errors, coverage))) => {
                    for (name, entry) in &entries {
                        event(&mut out, name, entry);
                    }
                    app_entries.extend(entries);
                    if let Some(coverage) = coverage {
                        repository_entries.insert(alias.clone(), coverage);
                    }
                    for error in errors {
                        out.error(alias, &error);
                    }
                }
                Ok(None) => {
                    // Like a missing command, keep the cache for other machines.
                    out.note(format!("{alias}: app unavailable; skipping"));
                    unavailable_apps.insert(alias.clone());
                    app_entries.extend(members.clone());
                    if let Some(coverage) = &old_coverage {
                        repository_entries.insert(alias.clone(), coverage.clone());
                    }
                }
                Err(err) => {
                    out.error(alias, &format!("{err:#}"));
                    app_entries.extend(selected);
                    keep_coverage(&mut repository_entries);
                }
            }
        }
    }
    if !opts.locked {
        crate::export::append(paths, &mut manifest, &app_entries, &unavailable_apps)?;
    }
    // Applying a plan publishes its snapshots under `commands`, so its preview must
    // not count on content still cached where version 2 locks kept it.
    let published: BTreeSet<String> = snapshots
        .keys()
        .chain(embedded.into_iter().flat_map(|e| e.keys()))
        .cloned()
        .collect();
    for skill in &mut manifest.skills {
        if skill.group.is_some()
            && published.contains(&skill.name)
            && let Some(entry) = app_entries.get(&skill.name)
        {
            skill.origin = Origin::Local(crate::app::skill_dir(paths, &skill.name, entry));
        }
    }

    // Excluded skills retain their lock entries across machines with different OSes
    // or profiles. Their owned links are removed by reconciliation below.
    let enabled = |skill: &Skill| skill.enabled(active);
    if let Some(names) = &opts.update {
        for name in names {
            if let Some(plugin) = manifest.plugins.iter().find(|p| &p.name == name) {
                if !plugin.enabled(active) {
                    bail!("plugin `{name}` isn't enabled on this machine");
                }
                continue;
            }
            match manifest.skills.iter().find(|s| &s.name == name) {
                None => bail!("`{name}` isn't in the manifest"),
                Some(skill) if !manifest::matches_os(&skill.targets.os) => {
                    bail!("`{name}` is not enabled on {}", std::env::consts::OS)
                }
                Some(skill) if !enabled(skill) => {
                    bail!("`{name}` isn't in this machine's profiles")
                }
                Some(_) => {}
            }
        }
    }
    let wants_update = |name: &str| {
        opts.update
            .as_ref()
            .is_some_and(|names| names.is_empty() || names.iter().any(|n| n == name))
    };

    let git_skills: Vec<(&Skill, &GitOrigin)> = manifest
        .skills
        .iter()
        .filter(|s| enabled(s))
        .filter_map(|s| match &s.origin {
            Origin::Git(origin) => Some((s, origin)),
            _ => None,
        })
        .collect();
    let stale: Vec<&(&Skill, &GitOrigin)> = git_skills
        .iter()
        .filter(|(s, origin)| {
            wants_update(&s.name)
                || !old_lock
                    .skills
                    .get(&s.name)
                    .is_some_and(|l| l.matches(origin))
        })
        .collect();

    // Resolve refs once per (url, ref) and fetch once per (url, commit).
    let refs: Vec<(String, Option<String>)> = if planned.is_some() {
        Vec::new()
    } else {
        dedup(
            stale
                .iter()
                .map(|(_, o)| (o.repo.url.clone(), o.repo.git_ref.clone())),
        )
    };
    let resolved: BTreeMap<_, _> = refs
        .iter()
        .cloned()
        .zip(par_map(&refs, |(url, r)| {
            match repository_commits.get(&(url.clone(), r.clone())) {
                Some(commit) => Ok(commit.clone()),
                None => git.resolve(url, r.as_deref()).map_err(|e| format!("{e:#}")),
            }
        }))
        .collect();

    let mut commits: BTreeMap<String, Result<CommitKey, String>> = BTreeMap::new();
    for (skill, origin) in &git_skills {
        let commit = if stale.iter().any(|(s, _)| s.name == skill.name) {
            if let Some(plan) = planned {
                Ok(plan.skills[&skill.name].commit.clone())
            } else {
                resolved[&(origin.repo.url.clone(), origin.repo.git_ref.clone())].clone()
            }
        } else {
            Ok(old_lock.skills[&skill.name].commit.clone())
        };
        commits.insert(
            skill.name.clone(),
            commit.map(|commit| CommitKey {
                url: origin.repo.url.clone(),
                commit,
            }),
        );
    }
    // Only each skill's own directory is unpacked, at store/<repo>/<commit>/<name>.
    let skill_dir = |url: &str, commit: &str, subdir: &str| {
        let dir = paths.store().join(git::cache_key(url)).join(commit);
        dir.join(store_name(subdir))
    };
    // A skill already in the store needs no network unless it must be located again.
    let fetches: Vec<CommitKey> = dedup(git_skills.iter().filter_map(|(skill, _)| {
        let key = commits[&skill.name].as_ref().ok()?;
        let needed = stale.iter().any(|(s, _)| s.name == skill.name)
            || !skill_dir(&key.url, &key.commit, &old_lock.skills[&skill.name].subdir).exists();
        needed.then(|| key.clone())
    }));
    let fetched: BTreeMap<_, _> = fetches
        .iter()
        .cloned()
        .zip(par_map(&fetches, |CommitKey { url, commit }| {
            git.ensure_commit(url, commit).map_err(|e| format!("{e:#}"))
        }))
        .collect();

    // Build the new lock, keeping the old entry for any skill that failed so a flaky
    // network never drops it.
    let mut lock = Lock {
        version: old_lock.version,
        commands: app_entries,
        repositories: repository_entries,
        skills: manifest
            .skills
            .iter()
            .filter(|s| !enabled(s))
            .filter_map(|s| Some((s.name.clone(), old_lock.skills.get(&s.name)?.clone())))
            .collect(),
        plugins: BTreeMap::new(),
    };
    let mut failed = BTreeSet::new();
    let mut candidates = BTreeMap::new();
    for (skill, origin) in &git_skills {
        let name = &skill.name;
        let entry = if stale.iter().any(|(s, _)| &s.name == name) {
            locate(git, origin, &commits[name], &fetched, &mut candidates, name)
        } else {
            Ok(old_lock.skills[name].clone())
        };
        match entry {
            Ok(entry) => {
                match old_lock.skills.get(name) {
                    None => out.event(
                        '+',
                        name,
                        format!("{} @ {}", entry.source, short(&entry.commit)),
                    ),
                    Some(old) if old == &entry => {}
                    Some(old) => {
                        let (mark, head) = if old.commit != entry.commit {
                            (
                                '↑',
                                format!("{} → {}", short(&old.commit), short(&entry.commit)),
                            )
                        } else {
                            ('~', format!("{} @ {}", entry.source, short(&entry.commit)))
                        };
                        match describe_change(git, old, &entry, &origin.repo.url, opts.patch) {
                            Ok(text) if text.trim().is_empty() => {
                                out.event(mark, name, format!("{head} (its files didn't change)"))
                            }
                            Ok(text) => {
                                out.event(mark, name, head);
                                out.block(&text);
                            }
                            Err(err) => {
                                out.event(mark, name, head);
                                out.note(format!("couldn't show what changed: {err:#}"));
                            }
                        }
                    }
                }
                lock.skills.insert(name.clone(), entry);
            }
            Err(err) => {
                out.error(name, &err);
                failed.insert(name.clone());
                if let Some(old) = old_lock.skills.get(name) {
                    lock.skills.insert(name.clone(), old.clone());
                }
            }
        }
    }
    for name in old_lock.skills.keys() {
        if !manifest.skills.iter().any(|s| &s.name == name) {
            out.event('-', name, String::new());
        }
    }

    if let Some(plan) = planned {
        for (name, entry) in &lock.skills {
            if !failed.contains(name) && plan.skills.get(name) != Some(entry) {
                bail!("update plan entry for `{name}` does not match the resolved skill");
            }
        }
    }
    let unpack: Vec<(CommitKey, String)> = dedup(
        git_skills
            .iter()
            .filter(|(s, _)| !failed.contains(&s.name))
            .filter_map(|(s, o)| {
                lock.skills.get(&s.name).map(|l| {
                    (
                        CommitKey {
                            url: o.repo.url.clone(),
                            commit: l.commit.clone(),
                        },
                        l.subdir.clone(),
                    )
                })
            })
            .filter(|(key, subdir)| !skill_dir(&key.url, &key.commit, subdir).exists()),
    );
    if !opts.dry_run {
        let results = par_map(&unpack, |(key, subdir)| {
            let CommitKey { url, commit } = key;
            let repo = match fetched.get(key) {
                Some(Ok(repo)) => repo.clone(),
                Some(Err(err)) => return Err(err.clone()),
                None => git
                    .ensure_commit(url, commit)
                    .map_err(|e| format!("{e:#}"))?,
            };
            unpack_skill(git, &repo, commit, subdir, &skill_dir(url, commit, subdir))
                .map_err(|e| format!("{e:#}"))
        });
        for ((CommitKey { url, commit }, subdir), result) in unpack.iter().zip(results) {
            if let Err(err) = result {
                for (skill, origin) in &git_skills {
                    if origin.repo.url == *url
                        && lock
                            .skills
                            .get(&skill.name)
                            .is_some_and(|l| &l.commit == commit && &l.subdir == subdir)
                    {
                        out.error(&skill.name, &err);
                        failed.insert(skill.name.clone());
                    }
                }
            }
        }
    }

    let mut unavailable = BTreeSet::new();
    for skill in &manifest.skills {
        let Origin::Command(origin) = &skill.origin else {
            continue;
        };
        let name = &skill.name;
        let old = old_lock.commands.get(name);
        if let Some(entry) = old {
            lock.commands.insert(name.clone(), entry.clone());
        }
        if !enabled(skill) {
            continue;
        }
        if opts.locked {
            let entry = old.context("validated command snapshot missing")?;
            let dir = crate::app::skill_dir(paths, name, entry);
            crate::export::Snapshot::capture(&dir)?
                .verify(&entry.snapshot)
                .with_context(|| format!("{name}: command snapshot is not cached or valid"))?;
        } else if opts.dry_run || !opts.run_commands {
            out.note(format!(
                "{name}: command import requires an explicit sync or update without --dry-run{}",
                if opts.dry_run && old.is_some() {
                    "; a changed export would delete the cached snapshot"
                } else {
                    ""
                }
            ));
            failed.insert(name.clone());
        } else if opts
            .update
            .as_ref()
            .is_none_or(|names| names.is_empty() || names.contains(name))
        {
            let result = crate::app::import(origin).and_then(|result| {
                let Some((entry, snapshot)) = result else {
                    return Ok(None);
                };
                let previous = old.map(|e| crate::app::skill_dir(paths, name, e));
                let changed = old != Some(&entry);
                let diff = if changed {
                    snapshot.diff(
                        previous.as_deref().filter(|p| p.is_dir()),
                        false,
                        opts.patch,
                    )?
                } else {
                    String::new()
                };
                snapshot
                    .install_at(&crate::app::skill_dir(paths, name, &entry), &entry.snapshot)?;
                if changed {
                    out.event(
                        if old.is_some() { '~' } else { '+' },
                        name,
                        format!("command {}", entry.snapshot.version),
                    );
                    out.block(&diff);
                }
                Ok(Some(entry))
            });
            match result {
                Ok(Some(entry)) => {
                    lock.commands.insert(name.clone(), entry);
                }
                Ok(None) => {
                    out.note(format!("{name}: app unavailable; skipping"));
                    unavailable.insert(name.clone());
                }
                Err(err) => {
                    out.error(name, &format!("{err:#}"));
                    failed.insert(name.clone());
                }
            }
        } else if old.is_none() {
            failed.insert(name.clone());
        }
    }
    let (plugin_entries, plugin_events) = crate::plugins::resolve(
        paths,
        git,
        &manifest.plugins,
        &old_lock.plugins,
        planned.map(|plan| &plan.plugins),
        active,
        opts,
    )?;
    let mut failed_plugins = BTreeSet::new();
    for event in plugin_events {
        match event {
            crate::plugins::Event::Added(name, detail) => out.event('+', &name, detail),
            crate::plugins::Event::Moved(name, old, new) => {
                out.event('↑', &name, format!("plugin {old} → {new}"))
            }
            crate::plugins::Event::Diff(text) => out.block(&text),
            crate::plugins::Event::Error(name, err) => {
                out.error(&name, &err);
                failed_plugins.insert(name);
            }
        }
    }
    for name in old_lock.plugins.keys() {
        if !manifest.plugins.iter().any(|p| &p.name == name) {
            out.event('-', name, "plugin".into());
        }
    }
    if let Some(plan) = planned {
        for (name, entry) in &plugin_entries {
            if !failed_plugins.contains(name) && plan.plugins.get(name) != Some(entry) {
                bail!("update plan entry for plugin `{name}` does not match the resolved plugin");
            }
        }
    }
    lock.plugins = plugin_entries;

    // Version 1 remains byte-for-byte stable for locked legacy installs.
    if !opts.locked
        && (!lock.commands.is_empty()
            || lock.repositories.values().any(|c| c.producer.is_some())
            || old_lock.version >= crate::lock::VERSION)
    {
        lock.version = crate::lock::VERSION;
    }
    lock.version = lock.version_for_plugins();

    // A skill that failed keeps its previous lock entry, store content and links, so a
    // flaky network or a broken upstream never uninstalls something that worked.
    for name in &failed {
        if let Some(entry) = old_lock.commands.get(name) {
            lock.commands.insert(name.clone(), entry.clone());
        }
        match old_lock.skills.get(name) {
            Some(old) => lock.skills.insert(name.clone(), old.clone()),
            None => lock.skills.remove(name),
        };
    }
    let recorded = State::load(&paths.state())?;

    // Work out where every link should point.
    let mut desired = BTreeMap::new();
    for skill in manifest.skills.iter().filter(|s| enabled(s)) {
        if unavailable.contains(&skill.name) {
            continue;
        }
        if failed.contains(&skill.name) {
            for agent in &skill.targets.agents {
                let link = agent.dir.join(&skill.name);
                if let Some(target) = recorded.get(&link) {
                    desired.insert(link, target.clone());
                }
            }
            continue;
        }
        let target = match &skill.origin {
            Origin::Command(_) => {
                let Some(entry) = lock.commands.get(&skill.name) else {
                    continue;
                };
                crate::app::skill_dir(paths, &skill.name, entry)
            }
            Origin::OptionalLocal(dir)
                if fs::metadata(dir).is_err_and(|e| e.kind() == ErrorKind::NotFound) =>
            {
                out.note(format!("{}: app path unavailable; skipping", skill.name));
                continue;
            }
            Origin::Git(origin) => {
                let entry = &lock.skills[&skill.name];
                skill_dir(&origin.repo.url, &entry.commit, &entry.subdir)
            }
            Origin::Local(dir) | Origin::OptionalLocal(dir) => {
                let embedded_content = embedded
                    .is_some_and(|snapshots| snapshots.contains_key(&skill.name))
                    || planning && snapshots.contains_key(&skill.name);
                // Without an export, a new app member has nothing to link yet.
                if (opts.dry_run || !opts.run_commands)
                    && !embedded_content
                    && manifest.apps.values().any(|app| app.selects(&skill.name))
                    && dir.starts_with(paths.store().join("commands"))
                    && !dir.join("SKILL.md").is_file()
                {
                    continue;
                }
                if !embedded_content && !dir.join("SKILL.md").is_file() {
                    out.error(
                        &skill.name,
                        &format!("{} has no SKILL.md", paths.tilde(dir)),
                    );
                    for agent in &skill.targets.agents {
                        let link = agent.dir.join(&skill.name);
                        if let Some(target) = recorded.get(&link) {
                            desired.insert(link, target.clone());
                        }
                    }
                    continue;
                }
                dir.clone()
            }
        };
        for agent in &skill.targets.agents {
            let link = agent.dir.join(&skill.name);
            if link != target {
                desired.insert(link, target.clone());
            }
        }
    }

    if opts.locked && lock != old_lock {
        bail!("skills.lock is out of date: run `skl sync` without --locked");
    }
    let state = reconcile(paths, &recorded, &desired, opts, &mut out)?;
    let installs = crate::plugins::apply(
        paths,
        &manifest.plugins,
        &lock.plugins,
        &failed_plugins,
        active,
        opts.dry_run,
    )?;
    for note in installs.notes {
        out.note(note);
    }
    for (name, err) in installs.errors {
        out.error(&name, &err);
    }
    for conflict in installs.conflicts {
        out.conflict(conflict);
    }
    out.plugins += installs.changed;

    if !opts.dry_run {
        if !opts.locked && (lock != old_lock || !paths.lock().exists()) {
            lock.save(&paths.lock())?;
        }
        state.save(&paths.state())?;
    }
    for path in garbage(paths, &lock, &state, &installs.state, &published)? {
        if opts.dry_run {
            out.note(format!("would delete cached {}", paths.tilde(&path)));
        } else {
            delete_cached(paths, &path)
                .with_context(|| format!("deleting cached {}", paths.tilde(&path)))?;
            out.note(format!("deleted cached {}", paths.tilde(&path)));
        }
        out.deleted += 1;
    }
    Ok((out.finish(&manifest, active), lock))
}

/// Summarizes how a skill's own files changed between two lock entries, as a
/// diffstat or, with `patch`, the full diff.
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
    let tree = |commit: &str, subdir: &str| {
        if subdir.is_empty() {
            commit.to_string()
        } else {
            format!("{commit}:{subdir}")
        }
    };
    git.diff(
        &repo,
        &tree(&old.commit, &old.subdir),
        &tree(&new.commit, &new.subdir),
        patch,
    )
}

/// Finds the directory holding the skill at a freshly resolved commit.
fn locate(
    git: &Git,
    origin: &GitOrigin,
    commit: &Result<CommitKey, String>,
    fetched: &BTreeMap<CommitKey, Result<PathBuf, String>>,
    cache: &mut BTreeMap<CommitKey, Vec<git::Candidate>>,
    name: &str,
) -> Result<LockedSkill, String> {
    let key = commit.clone()?;
    let repo = fetched[&key].clone()?;
    if !cache.contains_key(&key) {
        let found = git
            .candidates(&repo, &key.commit)
            .map_err(|e| format!("{e:#}"))?;
        cache.insert(key.clone(), found);
    }
    // A declared source's `subdir` limits name lookups to its collection.
    let candidates: Vec<git::Candidate> = cache[&key]
        .iter()
        .filter(|c| git::within(&c.subdir, origin.scope.as_deref()))
        .cloned()
        .collect();
    let candidates = &candidates;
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
        match crate::git::matching(candidates, name).as_slice() {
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
        commit: key.commit,
        subdir,
    })
}

/// Flattens a repo subdirectory into one store directory name, so a skill nested inside
/// another skill's directory never shares files with it. `@root` is the repo root.
pub(crate) fn store_name(subdir: &str) -> String {
    if subdir.is_empty() {
        return "@root".into();
    }
    subdir
        .replace('%', "%25")
        .replace('@', "%40")
        .replace('/', "%2F")
}

fn unpack_skill(git: &Git, repo: &Path, commit: &str, subdir: &str, dest: &Path) -> Result<()> {
    unpack_tree(git, repo, commit, subdir, dest, |tmp| {
        // Never publish a tree an agent can't read: SKILL.md must be a real file.
        let skill = tmp.join("SKILL.md");
        if !fs::symlink_metadata(&skill).is_ok_and(|m| m.is_file()) || fs::read(&skill).is_err() {
            bail!("SKILL.md at {} is not a readable file", short(commit));
        }
        Ok(())
    })
}

/// Unpacks one directory of a commit into the store through a temporary directory,
/// publishing it only once `check` accepts it.
pub(crate) fn unpack_tree(
    git: &Git,
    repo: &Path,
    commit: &str,
    subdir: &str,
    dest: &Path,
    check: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let parent = dest.parent().expect("store paths have a parent");
    fs::create_dir_all(parent)?;
    let name = dest
        .file_name()
        .expect("store paths have a name")
        .to_string_lossy();
    let tmp = parent.join(format!(".{name}.tmp-{}", std::process::id()));
    if tmp.exists() {
        fs::remove_dir_all(&tmp)?;
    }
    let result = git.export(repo, commit, subdir, &tmp).and_then(|_| {
        check(&tmp)?;
        Ok(fs::rename(&tmp, dest)?)
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    result
}

/// The links skl created on this machine, with the target each was given.
pub fn owned_links(paths: &Paths) -> Result<BTreeMap<PathBuf, PathBuf>> {
    State::load(&paths.state())
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default, rename = "link")]
    links: Vec<LinkRecord>,
}

#[derive(Serialize, Deserialize)]
struct LinkRecord {
    path: PathBuf,
    target: PathBuf,
}

impl State {
    fn load(path: &Path) -> Result<BTreeMap<PathBuf, PathBuf>> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(err) => return Err(err.into()),
        };
        let state: State =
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

/// Creates, repoints and removes links. skl owns a link only when the state file
/// records it with the target it still has. Only owned links are repointed or removed;
/// anything else at a link's path is a conflict unless `--force` moves it aside.
fn reconcile(
    paths: &Paths,
    recorded: &BTreeMap<PathBuf, PathBuf>,
    desired: &BTreeMap<PathBuf, PathBuf>,
    opts: &Options,
    out: &mut Report,
) -> Result<State> {
    enum Action {
        Keep { owned: bool },
        Create,
        Repoint,
        Force,
        Conflict,
    }
    let owned = |path: &Path, current: &Path| recorded.get(path).is_some_and(|t| t == current);

    let mut plan = Vec::with_capacity(desired.len());
    for (path, target) in desired {
        let current = match fs::symlink_metadata(path) {
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(err).with_context(|| format!("checking {}", path.display())),
            Ok(meta) => Some(meta),
        };
        let link_target = current
            .as_ref()
            .filter(|m| m.file_type().is_symlink())
            .and_then(|_| fs::read_link(path).ok());
        let action = match (&current, &link_target) {
            (None, _) => Action::Create,
            // Already right. A link someone else made stays theirs.
            (Some(_), Some(t)) if t == target => Action::Keep {
                owned: owned(path, t),
            },
            (Some(_), Some(t)) if owned(path, t) => Action::Repoint,
            (Some(_), _) if opts.force => Action::Force,
            (Some(_), _) => Action::Conflict,
        };
        plan.push((path, target, action));
    }

    // Record the links about to be made before making them, so a run that dies halfway
    // still knows which links it owns.
    let mut state = State::default();
    for (path, target, action) in &plan {
        if matches!(
            action,
            Action::Create | Action::Repoint | Action::Force | Action::Keep { owned: true }
        ) {
            state.links.push(LinkRecord {
                path: (*path).clone(),
                target: (*target).clone(),
            });
        }
    }
    if !opts.dry_run {
        let mut intent = State::default();
        intent.links.extend(
            recorded
                .iter()
                .filter(|(p, _)| !state.links.iter().any(|l| &l.path == *p))
                .map(|(p, t)| LinkRecord {
                    path: p.clone(),
                    target: t.clone(),
                }),
        );
        intent.links.extend(state.links.iter().map(|l| LinkRecord {
            path: l.path.clone(),
            target: l.target.clone(),
        }));
        intent.save(&paths.state())?;
    }

    for (path, target) in recorded.iter().filter(|(p, _)| !desired.contains_key(*p)) {
        if fs::read_link(path).is_ok_and(|current| current == *target) {
            if !opts.dry_run {
                fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
            }
            out.unlinked += 1;
        }
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut moved = 0;
    for (path, target, action) in plan {
        match action {
            Action::Keep { .. } => {}
            Action::Create => {
                if !opts.dry_run {
                    fs::create_dir_all(path.parent().expect("links have a parent"))?;
                    symlink(target, path).with_context(|| format!("linking {}", path.display()))?;
                }
                out.linked += 1;
            }
            Action::Repoint => {
                if !opts.dry_run {
                    fs::remove_file(path)?;
                    symlink(target, path).with_context(|| format!("linking {}", path.display()))?;
                }
                out.relinked += 1;
            }
            Action::Force => {
                // Every move gets its own directory, created fresh, so no backup can
                // ever replace another.
                moved += 1;
                let slot = paths.backups().join(format!("{stamp}-{}-{moved}", std::process::id()));
                let backup = slot.join(path.file_name().expect("links have a name"));
                if !opts.dry_run {
                    fs::create_dir_all(paths.backups())?;
                    fs::create_dir(&slot).with_context(|| format!("creating backup {}", slot.display()))?;
                    fs::write(slot.join("ORIGINAL_PATH"), format!("{}\n", path.display()))?;
                    fs::rename(path, &backup)
                        .with_context(|| format!("moving {} to {}", path.display(), backup.display()))?;
                    symlink(target, path).with_context(|| format!("linking {}", path.display()))?;
                }
                out.note(format!("moved {} to {}", paths.tilde(path), paths.tilde(&backup)));
                out.linked += 1;
            }
            Action::Conflict => out.conflict(format!(
                "{} already exists and skl didn't create it: move it, or rerun with --force to back it up",
                paths.tilde(path)
            )),
        }
    }
    Ok(state)
}

/// Lists the store commits and repo caches that neither the lock nor any owned link or
/// plugin install uses. A sync deletes exactly these, and a dry run prints them.
/// Sources come from the lock itself, so a skill kept on its old install after a
/// failed change of source keeps its files. `published` names app skills whose
/// snapshots belong under `commands` even if a preview hasn't written them.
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
        // Content cached by a version 2 lock stays where it is until re-exported.
        if !published.contains(name)
            && crate::export::stored(paths, name, entry).starts_with(store.join("xcode"))
        {
            live.insert(("xcode".into(), entry.snapshot.digest.clone()));
        }
    }
    for link in &state.links {
        if let Ok(rest) = link.target.strip_prefix(&store) {
            let mut parts = rest
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned());
            if let (Some(key), Some(commit)) = (parts.next(), parts.next()) {
                live.insert((key, commit));
            }
        }
    }
    live.extend(crate::plugins::live(paths, &lock.plugins, plugins)?);
    let mut keys: BTreeSet<String> = live.iter().map(|(key, _)| key.clone()).collect();
    // A complete empty wildcard still references its repository cache even
    // though it has no individual skills or store commits to keep alive.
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

/// Deletes one path `garbage` listed, and a store folder it leaves empty.
fn delete_cached(paths: &Paths, path: &Path) -> Result<()> {
    fs::remove_dir_all(path)?;
    let parent = path.parent().expect("cached content has a parent");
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

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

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
    fn new(dry_run: bool) -> Self {
        Self {
            dry_run,
            added: 0,
            updated: 0,
            removed: 0,
            linked: 0,
            relinked: 0,
            unlinked: 0,
            plugins: 0,
            deleted: 0,
            problems: 0,
        }
    }

    fn event(&mut self, mark: char, name: &str, detail: String) {
        match mark {
            '+' => self.added += 1,
            '-' => self.removed += 1,
            _ => self.updated += 1,
        }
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

    fn finish(&self, manifest: &manifest::Manifest, active: &Active) -> bool {
        let total = manifest.skills.iter().filter(|s| s.enabled(active)).count();
        let plugins = manifest
            .plugins
            .iter()
            .filter(|p| p.enabled(active))
            .count();
        let excluded = manifest.skills.len() + manifest.plugins.len() - total - plugins;
        let mut parts = Vec::new();
        for (count, label) in [
            (self.added, "added"),
            (self.updated, "updated"),
            (self.removed, "removed"),
            (self.linked, "links created"),
            (self.relinked, "links repointed"),
            (self.unlinked, "links removed"),
            (self.plugins, "plugin installs changed"),
            (self.deleted, "cached folders deleted"),
        ] {
            if count > 0 {
                parts.push(format!("{count} {label}"));
            }
        }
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

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(7)]
}

fn dedup<T: Ord>(items: impl Iterator<Item = T>) -> Vec<T> {
    items.collect::<BTreeSet<_>>().into_iter().collect()
}

/// Runs `f` over `items` on a few threads, keeping results in order.
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..items.len().min(8) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let result = f(item);
                    results.lock().unwrap()[i] = Some(result);
                }
            });
        }
    });
    results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|r| r.expect("every item ran"))
        .collect()
}
