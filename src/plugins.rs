//! Claude Code, Codex and Cursor plugins: skills together with agents, commands,
//! hooks and MCP servers. skl pins each plugin to a commit and unpacks it into the
//! store like a skill, then installs it via each harness's CLI (from a generated
//! marketplace under `<data>/plugins/<agent>`) or by copying into Cursor's local
//! plugin folder.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use toml::{Table, Value};

use crate::agents::Agent;
use crate::git::Git;
use crate::lock::LockedPlugin;
use crate::manifest;
use crate::paths::{self, Paths, display_dir, join_rel};

pub const MARKETPLACE: &str = "skl";

/// Agents that install plugins, and how skl drives each one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Harness {
    ClaudeCode,
    Codex,
    Cursor,
}

#[derive(Clone, Copy)]
enum Backend {
    Cli(&'static str),
    LocalCopy,
}

impl fmt::Display for Harness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

impl Harness {
    pub const ALL: [Self; 3] = [Self::ClaudeCode, Self::Codex, Self::Cursor];

    pub fn id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
        }
    }

    pub fn named(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|h| h.id() == id)
    }

    fn backend(self) -> Backend {
        match self {
            Self::ClaudeCode => Backend::Cli("claude"),
            Self::Codex => Backend::Cli("codex"),
            Self::Cursor => Backend::LocalCopy,
        }
    }

    pub fn available(self, paths: &Paths) -> Result<bool> {
        match self.backend() {
            Backend::Cli(program) => Ok(crate::app::executable(program)?.is_some()),
            Backend::LocalCopy => Ok(paths.home.join(".cursor").is_dir()),
        }
    }

    pub fn absence(self) -> String {
        match self.backend() {
            Backend::Cli(program) => format!("`{program}` isn't installed"),
            Backend::LocalCopy => "Cursor isn't installed (no ~/.cursor)".into(),
        }
    }

    fn marketplaces(self) -> &'static [&'static str] {
        match self {
            Self::ClaudeCode => &[".claude-plugin/marketplace.json"],
            Self::Codex => &[
                ".agents/plugins/marketplace.json",
                ".claude-plugin/marketplace.json",
            ],
            Self::Cursor => &[".cursor-plugin/marketplace.json"],
        }
    }

    fn manifests(self) -> &'static [&'static str] {
        match self {
            Self::ClaudeCode => &[".claude-plugin/plugin.json"],
            Self::Codex => &[
                ".codex-plugin/plugin.json",
                ".claude-plugin/plugin.json",
                ".cursor-plugin/plugin.json",
            ],
            Self::Cursor => &[".cursor-plugin/plugin.json", "plugin.json"],
        }
    }

    fn accepts(self, files: &BTreeSet<&str>, dir: &str) -> bool {
        if self
            .manifests()
            .iter()
            .any(|m| files.contains(join_rel(dir, m).as_str()))
        {
            return true;
        }
        self == Self::ClaudeCode
            && ["skills/", "agents/", "commands/"].iter().any(|folder| {
                let prefix = join_rel(dir, folder);
                files.iter().any(|f| f.starts_with(&prefix))
            })
    }

    fn install_args(self, id: &str) -> Vec<String> {
        match self {
            Self::ClaudeCode => args(&["plugin", "install", id, "--scope", "user", "--json"]),
            Self::Codex | Self::Cursor => args(&["plugin", "add", id, "--json"]),
        }
    }

    fn uninstall_args(self, id: &str) -> Vec<String> {
        match self {
            Self::ClaudeCode => args(&["plugin", "uninstall", id, "--scope", "user", "--json"]),
            Self::Codex | Self::Cursor => args(&["plugin", "remove", id, "--json"]),
        }
    }

    fn reload(self) -> &'static str {
        match self {
            Self::ClaudeCode => "restart Claude Code or run /reload-plugins",
            Self::Codex => "restart Codex",
            Self::Cursor => "reload the Cursor window",
        }
    }

    fn label(self, name: &str) -> String {
        match self {
            Self::Cursor => name.to_owned(),
            Self::ClaudeCode | Self::Codex => format!("{name}@{MARKETPLACE}"),
        }
    }

    fn copies(self) -> bool {
        self != Self::ClaudeCode
    }

    fn marketplace_path(self, output: &str, name: &str) -> Result<Option<PathBuf>> {
        let value = parse_json(output)?;
        let (entries, key) = match self {
            Self::ClaudeCode => (value.as_array(), "path"),
            Self::Codex | Self::Cursor => (
                value
                    .get("marketplaces")
                    .and_then(serde_json::Value::as_array),
                "root",
            ),
        };
        Ok(entries.into_iter().flatten().find_map(|entry| {
            (entry.get("name")?.as_str()? == name)
                .then(|| entry.get(key)?.as_str().map(PathBuf::from))?
        }))
    }

    fn installed_ids(self, output: &str) -> Result<BTreeSet<String>> {
        let value = parse_json(output)?;
        let (entries, key) = match self {
            Self::ClaudeCode => (value.as_array(), "id"),
            Self::Codex | Self::Cursor => (
                value.get("installed").and_then(serde_json::Value::as_array),
                "pluginId",
            ),
        };
        Ok(entries
            .into_iter()
            .flatten()
            .filter_map(|e| Some(e.get(key)?.as_str()?.to_owned()))
            .collect())
    }
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn parse_json(output: &str) -> Result<serde_json::Value> {
    if let Ok(value) = serde_json::from_str(output.trim()) {
        return Ok(value);
    }
    let start = output.find(['[', '{']).context("expected JSON output")?;
    let tail = output.get(start..).context("expected JSON output")?;
    serde_json::from_str(tail.trim()).context("expected JSON output")
}

/// A `[plugins.<name>]` entry.
pub struct Plugin {
    pub name: String,
    pub repo: manifest::GitSource,
    pub plugin: String,
    pub subdir: Subdir,
    pub targets: manifest::Targets<Harness>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subdir {
    Marketplace,
    All(String),
    PerAgent(BTreeMap<Harness, String>),
}

impl Subdir {
    fn get(&self, harness: Harness) -> Option<&str> {
        match self {
            Self::Marketplace => None,
            Self::All(dir) => Some(dir),
            Self::PerAgent(dirs) => dirs.get(&harness).map(String::as_str),
        }
    }
}

impl Plugin {
    pub fn enabled(&self, active: &crate::profile::Active) -> bool {
        self.targets.enabled(active)
    }
}

pub fn parse(value: Option<Value>, default_agents: &[Agent], paths: &Paths) -> Result<Vec<Plugin>> {
    let table = match value {
        None => return Ok(Vec::new()),
        Some(Value::Table(table)) => table,
        Some(_) => bail!("`plugins` must be a table"),
    };
    if paths.project.is_some() && !table.is_empty() {
        bail!("plugins install for your user account: declare them in the global manifest");
    }
    let mut plugins = Vec::with_capacity(table.len());
    for (name, value) in table {
        manifest::validate_name(&name)?;
        plugins.push(
            parse_one(&name, value, default_agents).with_context(|| format!("plugin `{name}`"))?,
        );
    }
    Ok(plugins)
}

pub fn parse_one(name: &str, value: Value, default_agents: &[Agent]) -> Result<Plugin> {
    let mut table = match value {
        Value::String(source) => Table::from_iter([("source".into(), Value::String(source))]),
        Value::Table(table) => table,
        _ => bail!("expected a source string or a table"),
    };
    if let Some(key) = table.keys().find(|k| {
        !matches!(
            k.as_str(),
            "source" | "ref" | "plugin" | "subdir" | "agents" | "profiles" | "os"
        )
    }) {
        bail!(
            "unknown key `{key}`: plugins support source, ref, plugin, subdir, agents, profiles, and os"
        );
    }
    let plugin = manifest::take_non_empty_str(&mut table, "plugin")?.unwrap_or_else(|| name.into());
    let subdir = parse_subdir(table.remove("subdir"))?;
    let agents = parse_plugin_agents(&mut table, default_agents)?;
    let source = manifest::take_non_empty_str(&mut table, "source")?
        .context("set exactly one of `source`, `path` or `command`")?;
    let git_ref = manifest::take_non_empty_str(&mut table, "ref")?;
    let os = manifest::parse_os(&mut table)?;
    let profiles = manifest::parse_profiles(&mut table)?;
    let url = manifest::source_url(&source)?;
    Ok(Plugin {
        name: name.to_owned(),
        repo: manifest::GitSource {
            source,
            url,
            git_ref,
        },
        plugin,
        subdir,
        targets: manifest::Targets {
            agents,
            profiles,
            os,
        },
    })
}

fn parse_subdir(value: Option<Value>) -> Result<Subdir> {
    let dir_of = |dir: &str| manifest::directory(dir).map(Option::unwrap_or_default);
    match value {
        None => Ok(Subdir::Marketplace),
        Some(Value::String(dir)) => Ok(Subdir::All(dir_of(&dir)?)),
        Some(Value::Table(dirs)) => {
            let mut parsed = BTreeMap::new();
            for (agent, dir) in dirs {
                let harness = Harness::named(&agent).with_context(|| {
                    format!("`subdir` names `{agent}`, which doesn't install plugins: use claude-code, codex or cursor")
                })?;
                let Value::String(dir) = dir else {
                    bail!("`subdir.{agent}` must be a string");
                };
                parsed.insert(harness, dir_of(&dir)?);
            }
            Ok(Subdir::PerAgent(parsed))
        }
        Some(_) => bail!("`subdir` must be a string or a table of agents"),
    }
}

fn parse_plugin_agents(table: &mut Table, defaults: &[Agent]) -> Result<Vec<Harness>> {
    let names = manifest::strings(table, "agents")?;
    if names.is_empty() {
        let agents: Vec<_> = defaults
            .iter()
            .filter_map(|a| Harness::named(&a.id))
            .collect();
        if agents.is_empty() {
            bail!(
                "none of the manifest's agents install plugins: set agents to claude-code, codex or cursor"
            );
        }
        return Ok(agents);
    }
    let mut agents = Vec::new();
    for id in names {
        let harness = Harness::named(&id).with_context(|| {
            format!("`{id}` doesn't install plugins: use claude-code, codex or cursor")
        })?;
        if !agents.contains(&harness) {
            agents.push(harness);
        }
    }
    Ok(agents)
}

impl LockedPlugin {
    pub fn matches(&self, plugin: &Plugin) -> bool {
        self.same_source(plugin)
            && plugin.targets.agents.iter().all(|harness| {
                self.subdirs.get(harness.id()).is_some_and(|locked| {
                    plugin
                        .subdir
                        .get(*harness)
                        .is_none_or(|wanted| wanted == locked)
                })
            })
    }

    pub fn same_source(&self, plugin: &Plugin) -> bool {
        self.source == plugin.repo.source
            && crate::git::pin_matches(
                plugin.repo.git_ref.as_deref(),
                self.git_ref.as_deref(),
                &self.commit,
            )
            && self.plugin == plugin.plugin
    }
}

pub fn check(paths: &Paths, plugin: &Plugin) -> Result<BTreeMap<String, String>> {
    let git = Git::new(paths.repos());
    Ok(resolve(&git, plugin, None)?.subdirs)
}

fn locate(
    git: &Git,
    repo: &Path,
    commit: &str,
    plugin: &Plugin,
) -> Result<BTreeMap<String, String>> {
    let files = git.files(repo, commit)?;
    let set: BTreeSet<&str> = files.iter().map(String::as_str).collect();
    let mut dirs = BTreeMap::new();
    for &harness in &plugin.targets.agents {
        let dir = match plugin.subdir.get(harness) {
            Some(dir) => dir.to_owned(),
            None => from_marketplace(git, repo, commit, &set, harness, &plugin.plugin)?
                .with_context(|| {
                    format!(
                        "no marketplace in {} lists plugin `{}` for {harness}: set `subdir` to its folder",
                        plugin.repo.source, plugin.plugin
                    )
                })?,
        };
        if !harness.accepts(&set, &dir) {
            bail!(
                "{} has no plugin {harness} reads in `{}`: it needs {}",
                plugin.repo.source,
                display_dir(&dir),
                harness.manifests().join(" or ")
            );
        }
        dirs.insert(harness.id().to_owned(), dir);
    }
    Ok(dirs)
}

fn from_marketplace(
    git: &Git,
    repo: &Path,
    commit: &str,
    files: &BTreeSet<&str>,
    harness: Harness,
    name: &str,
) -> Result<Option<String>> {
    for file in harness.marketplaces() {
        if !files.contains(file) {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(&git.read(repo, commit, file)?)
            .with_context(|| format!("invalid {file}"))?;
        let root = value
            .get("metadata")
            .and_then(|m| m.get("pluginRoot"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let Some(entry) = value
            .get("plugins")
            .and_then(serde_json::Value::as_array)
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|e| e.get("name").and_then(serde_json::Value::as_str) == Some(name))
            })
        else {
            continue;
        };
        let source = match entry.get("source") {
            Some(serde_json::Value::String(source)) => source.clone(),
            Some(serde_json::Value::Object(source))
                if source.get("source").and_then(serde_json::Value::as_str) == Some("local") =>
            {
                source
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            }
            _ => bail!(
                "{file} lists `{name}` from another repository, which skl doesn't follow yet: set `source` to that repository"
            ),
        };
        let relative = match source.strip_prefix("./") {
            Some(rest) => rest.to_owned(),
            None if source == "." => String::new(),
            None => join_rel(root.trim_start_matches("./").trim_end_matches('/'), &source),
        };
        let dir = relative.trim_end_matches('/');
        if dir.is_empty() {
            return Ok(Some(String::new()));
        }
        return Ok(Some(
            manifest::directory(dir)
                .with_context(|| format!("{file} lists `{name}` outside the repository"))?
                .unwrap_or_default(),
        ));
    }
    Ok(None)
}

/// Resolve one plugin at a reviewed or pinned commit, or at the requested ref.
pub fn resolve(git: &Git, plugin: &Plugin, pinned: Option<&str>) -> Result<LockedPlugin> {
    let commit = match pinned {
        Some(commit) => commit.to_owned(),
        None => git.resolve(&plugin.repo.url, plugin.repo.git_ref.as_deref())?,
    };
    let repo = git.ensure_commit(&plugin.repo.url, &commit)?;
    let subdirs = locate(git, &repo, &commit, plugin)?;
    Ok(LockedPlugin {
        source: plugin.repo.source.clone(),
        git_ref: plugin.repo.git_ref.clone(),
        plugin: plugin.plugin.clone(),
        commit,
        subdirs,
    })
}

pub fn ensure_unpacked(
    paths: &Paths,
    git: &Git,
    plugin: &Plugin,
    commit: &str,
    dir: &str,
) -> Result<()> {
    let dest = paths.store_dir(&plugin.repo.url, commit, dir);
    if dest.is_dir() {
        return Ok(());
    }
    let repo = git.ensure_commit(&plugin.repo.url, commit)?;
    crate::sync::unpack_tree(git, &repo, commit, dir, &dest, |_| Ok(()))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    // Preserve records from harnesses unknown to this version.
    pub agent: String,
    pub name: String,
    pub id: String,
    pub target: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub installed: Vec<Installed>,
}

impl State {
    pub fn path(paths: &Paths) -> PathBuf {
        paths.data.join("plugins/state.toml")
    }

    pub fn load(paths: &Paths) -> Result<Self> {
        let path = Self::path(paths);
        match paths::read_optional(&path)? {
            Some(text) => {
                toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))
            }
            None => Ok(Self::default()),
        }
    }

    fn save(&self, paths: &Paths) -> Result<()> {
        crate::write_atomic(&Self::path(paths), toml::to_string(self)?.as_bytes())
    }

    pub fn get(&self, agent: Harness, name: &str) -> Option<&Installed> {
        self.installed
            .iter()
            .find(|i| i.agent == agent.id() && i.name == name)
    }

    fn set(&mut self, record: Installed) {
        self.installed
            .retain(|i| !(i.agent == record.agent && i.name == record.name));
        self.installed.push(record);
        self.installed
            .sort_by(|a, b| (&a.agent, &a.name).cmp(&(&b.agent, &b.name)));
    }

    fn drop(&mut self, agent: Harness, name: &str) {
        self.installed
            .retain(|i| !(i.agent == agent.id() && i.name == name));
    }

    fn revert(
        &mut self,
        paths: &Paths,
        agent: Harness,
        name: &str,
        previous: Option<&Installed>,
    ) -> Result<()> {
        match previous {
            Some(record) => self.set(record.clone()),
            None => self.drop(agent, name),
        }
        self.save(paths)
    }
}

pub fn marketplace_dir(paths: &Paths, harness: Harness) -> PathBuf {
    paths.data.join("plugins").join(harness.id())
}

pub fn local_dir(paths: &Paths) -> PathBuf {
    paths.home.join(".cursor/plugins/local")
}

fn own_name(harness: Harness, dir: &Path) -> Option<String> {
    harness.manifests().iter().find_map(|m| {
        let text = fs::read_to_string(dir.join(m)).ok()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        Some(value.get("name")?.as_str()?.to_owned())
    })
}

#[derive(Default)]
pub struct Outcome {
    pub notes: Vec<String>,
    pub errors: Vec<(String, String)>,
    pub conflicts: Vec<String>,
    pub changed: usize,
    pub state: State,
}

struct HarnessSync<'a> {
    paths: &'a Paths,
    harness: Harness,
    out: &'a mut Outcome,
}

pub fn apply(
    paths: &Paths,
    plugins: &[Plugin],
    locked: &BTreeMap<String, LockedPlugin>,
    failed: &BTreeSet<String>,
    active: &crate::profile::Active,
    dry_run: bool,
) -> Result<Outcome> {
    let mut outcome = Outcome {
        state: State::load(paths)?,
        ..Outcome::default()
    };
    let mut reload = Vec::new();
    for harness in Harness::ALL {
        let desired = desired_for_harness(paths, plugins, locked, active, harness, |name| {
            failed.contains(name) && outcome.state.get(harness, name).is_none()
        });
        let recorded: Vec<_> = outcome
            .state
            .installed
            .iter()
            .filter(|i| i.agent == harness.id())
            .cloned()
            .collect();
        if desired.is_empty() && recorded.is_empty() {
            continue;
        }
        let mut owners: BTreeMap<&str, &str> = BTreeMap::new();
        for (name, (own, _)) in &desired {
            if let Some(other) = owners.insert(own, name) {
                bail!(
                    "plugins `{other}` and `{name}` are both named `{own}` for {harness}; keep one"
                );
            }
        }
        if !harness.available(paths)? {
            outcome.notes.push(format!(
                "{harness}: {}, so its plugins are skipped",
                harness.absence()
            ));
            continue;
        }
        let before = outcome.changed;
        let mut sync = HarnessSync {
            paths,
            harness,
            out: &mut outcome,
        };
        if dry_run {
            sync.preview(&recorded, &desired);
            continue;
        }
        match harness.backend() {
            Backend::Cli(program) => sync.apply_cli(program, &recorded, &desired)?,
            Backend::LocalCopy => sync.apply_copies(&recorded, &desired)?,
        }
        if outcome.changed > before {
            reload.push(harness.reload());
        }
    }
    if let Some((last, rest)) = reload.split_last() {
        let steps = if rest.is_empty() {
            (*last).to_string()
        } else {
            format!("{}, and {last}", rest.join(", "))
        };
        outcome
            .notes
            .push(format!("{steps} to load plugin changes"));
    }
    Ok(outcome)
}

fn desired_for_harness(
    paths: &Paths,
    plugins: &[Plugin],
    locked: &BTreeMap<String, LockedPlugin>,
    active: &crate::profile::Active,
    harness: Harness,
    skip: impl Fn(&str) -> bool,
) -> BTreeMap<String, (String, PathBuf)> {
    let mut desired = BTreeMap::new();
    for plugin in plugins
        .iter()
        .filter(|p| p.enabled(active) && p.targets.agents.contains(&harness))
    {
        let Some(entry) = locked.get(&plugin.name) else {
            continue;
        };
        let Some(dir) = entry.subdirs.get(harness.id()) else {
            continue;
        };
        if skip(&plugin.name) {
            continue;
        }
        let target = paths.store_dir(&plugin.repo.url, &entry.commit, dir);
        let own = own_name(harness, &target).unwrap_or_else(|| entry.plugin.clone());
        desired.insert(plugin.name.clone(), (own, target));
    }
    desired
}

impl Outcome {
    fn change(&mut self, note: String) {
        self.changed += 1;
        self.notes.push(note);
    }

    fn error(&mut self, name: &str, message: String) {
        self.errors.push((name.into(), message));
    }
}

impl HarnessSync<'_> {
    fn uninstalled(&mut self, record: &Installed) -> Result<()> {
        let h = self.harness;
        self.out.state.drop(h, &record.name);
        self.out.state.save(self.paths)?;
        self.out
            .change(format!("uninstalled {} from {h}", record.id));
        Ok(())
    }

    fn preview(&mut self, recorded: &[Installed], desired: &BTreeMap<String, (String, PathBuf)>) {
        let h = self.harness;
        for (name, (own, target)) in desired {
            let action = match recorded.iter().find(|i| &i.name == name) {
                None => "install",
                Some(record) if &record.target != target => "update",
                Some(_) => continue,
            };
            let id = h.label(own);
            self.out.change(format!("would {action} {id} in {h}"));
            self.out.state.set(Installed {
                agent: h.id().into(),
                name: name.clone(),
                id,
                target: target.clone(),
                digest: None,
            });
        }
        for record in recorded.iter().filter(|r| !desired.contains_key(&r.name)) {
            self.out
                .change(format!("would uninstall {} from {h}", h.label(&record.id)));
            self.out.state.drop(h, &record.name);
        }
    }

    fn apply_cli(
        &mut self,
        program: &str,
        recorded: &[Installed],
        desired: &BTreeMap<String, (String, PathBuf)>,
    ) -> Result<()> {
        let h = self.harness;
        let installed = match run_cli(program, &args(&["plugin", "list", "--json"]))
            .and_then(|out| h.installed_ids(&out))
        {
            Ok(installed) => installed,
            Err(err) => {
                self.out.error(h.id(), format!("listing plugins: {err:#}"));
                return Ok(());
            }
        };
        for record in recorded.iter().filter(|r| !desired.contains_key(&r.name)) {
            if installed.contains(&record.id)
                && let Err(err) = run_cli(program, &h.uninstall_args(&record.id))
            {
                self.out
                    .error(&record.name, format!("{h} uninstall: {err:#}"));
                continue;
            }
            self.uninstalled(record)?;
        }
        let marketplace = marketplace_dir(self.paths, h);
        write_marketplace(&marketplace, desired)?;
        if desired.is_empty() {
            return Ok(());
        }
        if let Err(err) = register_marketplace(h, program, &marketplace) {
            self.out.error(h.id(), format!("{err:#}"));
            return Ok(());
        }
        for (name, (own, target)) in desired {
            self.install_cli_one(program, &installed, name, own, target)?;
        }
        Ok(())
    }

    fn install_cli_one(
        &mut self,
        program: &str,
        installed: &BTreeSet<String>,
        name: &str,
        own: &str,
        target: &Path,
    ) -> Result<()> {
        let h = self.harness;
        let id = format!("{own}@{MARKETPLACE}");
        if let Some(other) = installed.iter().find(|i| {
            i.split_once('@')
                .is_some_and(|(n, m)| n == own && m != MARKETPLACE)
        }) {
            self.out.conflicts.push(format!(
                "{h} already has {other} installed outside skl: uninstall it there, or remove [plugins.{name}]"
            ));
            return Ok(());
        }
        let previous = self.out.state.get(h, name).cloned();
        let present = installed.contains(&id);
        let moved = previous.as_ref().is_some_and(|p| p.target != target);
        let renamed = previous.as_ref().filter(|p| p.id != id);
        self.out.state.set(Installed {
            agent: h.id().into(),
            name: name.to_owned(),
            id: id.clone(),
            target: target.to_path_buf(),
            digest: None,
        });
        self.out.state.save(self.paths)?;
        if let Some(old) = renamed
            && installed.contains(&old.id)
            && let Err(err) = run_cli(program, &h.uninstall_args(&old.id))
        {
            self.out.error(name, format!("{h}: {err:#}"));
        }
        if moved && !h.copies() {
            self.out.change(format!("updated {id} in {h}"));
        }
        let action = if !present || renamed.is_some() {
            Some("installed")
        } else if moved && h.copies() {
            Some("updated")
        } else {
            None
        };
        if let Some(action) = action {
            match run_cli(program, &h.install_args(&id)) {
                Ok(_) => {
                    self.out.change(format!("{action} {id} in {h}"));
                }
                Err(err) => {
                    self.out
                        .state
                        .revert(self.paths, h, name, previous.as_ref())?;
                    self.out.error(name, format!("{h} install: {err:#}"));
                }
            }
        }
        Ok(())
    }

    fn apply_copies(
        &mut self,
        recorded: &[Installed],
        desired: &BTreeMap<String, (String, PathBuf)>,
    ) -> Result<()> {
        let local = local_dir(self.paths);
        let h = self.harness;
        for record in recorded.iter().filter(|r| !desired.contains_key(&r.name)) {
            let dir = local.join(&record.id);
            if is_our_copy(&local, record)? {
                fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
            } else if dir.symlink_metadata().is_ok() {
                self.out
                    .conflicts
                    .push(changed_copy_msg(self.paths, &local, record));
            }
            self.uninstalled(record)?;
        }
        for (name, (own, target)) in desired {
            let previous = self.out.state.get(h, name).cloned();
            match self.install_copy_one(&local, previous.as_ref(), name, own, target) {
                Ok(Some(action)) => {
                    self.out.change(format!("{action} {own} in {h}"));
                }
                Ok(None) => {}
                Err(err) => {
                    if !local.join(own).exists() {
                        self.out
                            .state
                            .revert(self.paths, h, name, previous.as_ref())?;
                    }
                    self.out.error(name, format!("{h} install: {err:#}"));
                }
            }
        }
        Ok(())
    }

    fn install_copy_one(
        &mut self,
        local: &Path,
        previous: Option<&Installed>,
        name: &str,
        own: &str,
        target: &Path,
    ) -> Result<Option<&'static str>> {
        let h = self.harness;
        let wanted = digest(target)?;
        let dir = local.join(own);
        let owned = previous.map_or(Ok(false), |record| is_our_copy(local, record))?;
        let present = dir.symlink_metadata().is_ok();
        let same_folder = previous.is_some_and(|p| p.id == own);
        if present && !(owned && same_folder) {
            match previous.filter(|_| same_folder) {
                Some(record) => {
                    self.out
                        .conflicts
                        .push(changed_copy_msg(self.paths, local, record));
                    self.out.state.drop(h, name);
                    self.out.state.save(self.paths)?;
                }
                None => self.out.conflicts.push(format!(
                    "{} already exists outside skl: move it aside, or remove [plugins.{name}]",
                    self.paths.tilde(&dir)
                )),
            }
            return Ok(None);
        }
        if let Some(record) = previous.filter(|p| present && p.digest.as_deref() == Some(&wanted)) {
            if record.target != target {
                self.out.state.set(Installed {
                    target: target.to_path_buf(),
                    ..record.clone()
                });
                self.out.state.save(self.paths)?;
            }
            return Ok(None);
        }
        self.out.state.set(Installed {
            agent: h.id().into(),
            name: name.to_owned(),
            id: own.to_owned(),
            target: target.to_path_buf(),
            digest: Some(wanted.clone()),
        });
        self.out.state.save(self.paths)?;
        fs::create_dir_all(local)?;
        let staging = local
            .parent()
            .context("Cursor's plugin folder has no parent")?
            .join(format!(".skl-{own}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&staging);
        copy_tree(target, &staging)
            .with_context(|| format!("copying {}", self.paths.tilde(target)))?;
        if present {
            fs::remove_dir_all(&dir).with_context(|| format!("replacing {}", dir.display()))?;
        }
        fs::rename(&staging, &dir).with_context(|| format!("installing {}", dir.display()))?;
        if digest(&dir)? != wanted {
            bail!(
                "{} doesn't match the plugin after copying",
                self.paths.tilde(&dir)
            );
        }
        if let Some(old) = previous.filter(|p| p.id != own)
            && is_our_copy(local, old)?
        {
            fs::remove_dir_all(local.join(&old.id))?;
        }
        Ok(Some(if present || previous.is_some() {
            "updated"
        } else {
            "installed"
        }))
    }
}

fn is_our_copy(local: &Path, record: &Installed) -> Result<bool> {
    let dir = local.join(&record.id);
    match fs::symlink_metadata(&dir) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("checking {}", dir.display())),
        Ok(meta) => Ok(meta.is_dir() && record.digest.as_deref() == digest(&dir).ok().as_deref()),
    }
}

fn changed_copy_msg(paths: &Paths, local: &Path, record: &Installed) -> String {
    format!(
        "{} changed since skl copied it, so skl left it in place and no longer manages it",
        paths.tilde(&local.join(&record.id))
    )
}

fn copy_tree(source: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    for path in paths::sorted_children(source)? {
        let name = path.file_name().context("plugin entry has no filename")?;
        let target = dest.join(name);
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            copy_tree(&path, &target)?;
        } else if meta.file_type().is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&path)?, &target)?;
        } else if meta.is_file() {
            fs::copy(&path, &target)?;
        } else {
            bail!("unsupported file in plugin: {}", path.display());
        }
    }
    Ok(())
}

pub fn digest(root: &Path) -> Result<String> {
    fn visit(root: &Path, dir: &Path, hash: &mut Sha256) -> Result<()> {
        for path in paths::sorted_children(dir)? {
            let meta = fs::symlink_metadata(&path)?;
            let relative = path.strip_prefix(root)?.as_os_str().as_encoded_bytes();
            hash.update(u64::try_from(relative.len())?.to_le_bytes());
            hash.update(relative);
            if meta.is_dir() {
                hash.update(b"dir");
                visit(root, &path, hash)?;
            } else if meta.file_type().is_symlink() {
                let link = fs::read_link(&path)?;
                let link = link.as_os_str().as_encoded_bytes();
                hash.update(b"link");
                hash.update(u64::try_from(link.len())?.to_le_bytes());
                hash.update(link);
            } else if meta.is_file() {
                hash.update(if meta.permissions().mode() & 0o111 != 0 {
                    b"exec"
                } else {
                    b"file"
                });
                let bytes = fs::read(&path)?;
                hash.update(u64::try_from(bytes.len())?.to_le_bytes());
                hash.update(bytes);
            } else {
                bail!("unsupported file in plugin: {}", path.display());
            }
        }
        Ok(())
    }
    let mut hash = Sha256::new();
    visit(root, root, &mut hash)?;
    Ok(paths::hex_bytes(hash.finalize()))
}

fn write_marketplace(dir: &Path, desired: &BTreeMap<String, (String, PathBuf)>) -> Result<()> {
    fs::create_dir_all(dir.join(".claude-plugin"))?;
    let mut entries = Vec::new();
    for (own, target) in desired.values() {
        let link = dir.join(own);
        if fs::read_link(&link).ok().as_deref() != Some(target.as_path()) {
            let tmp = dir.join(format!(".{own}.tmp-{}", std::process::id()));
            let _ = fs::remove_file(&tmp);
            std::os::unix::fs::symlink(target, &tmp)
                .with_context(|| format!("linking {}", link.display()))?;
            fs::rename(&tmp, &link).with_context(|| format!("linking {}", link.display()))?;
        }
        entries.push(serde_json::json!({ "name": own, "source": format!("./{own}") }));
    }
    let wanted: BTreeSet<&str> = desired.values().map(|(own, _)| own.as_str()).collect();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_symlink() && !wanted.contains(paths::file_name(&path).as_str()) {
            fs::remove_file(&path)?;
        }
    }
    let marketplace = serde_json::json!({
        "name": MARKETPLACE,
        "owner": { "name": "skl" },
        "metadata": { "description": "Plugins pinned by skl. Edit skills.toml instead." },
        "plugins": entries,
    });
    crate::write_atomic(
        &dir.join(".claude-plugin/marketplace.json"),
        serde_json::to_string_pretty(&marketplace)?.as_bytes(),
    )
}

fn register_marketplace(harness: Harness, program: &str, dir: &Path) -> Result<()> {
    let listed = run_cli(program, &args(&["plugin", "marketplace", "list", "--json"]))?;
    match harness.marketplace_path(&listed, MARKETPLACE)? {
        Some(path) if same_path(&path, dir) => Ok(()),
        Some(path) => bail!(
            "a marketplace named `{MARKETPLACE}` already points at {}: remove it from {harness} so skl can register its own",
            path.display()
        ),
        None => {
            let path = dir.to_string_lossy().into_owned();
            run_cli(
                program,
                &args(&["plugin", "marketplace", "add", &path, "--json"]),
            )
            .map(|_| ())
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn run_cli(program: &str, cli_args: &[String]) -> Result<String> {
    const TIMEOUT: Duration = Duration::from_secs(300);
    let mut child = Command::new(program)
        .args(cli_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {program}"))?;
    let mut stdout = child.stdout.take().context("child stdout was not piped")?;
    let mut stderr = child.stderr.take().context("child stderr was not piped")?;
    let out = std::thread::spawn(move || {
        let mut text = String::new();
        stdout.read_to_string(&mut text).map(|_| text)
    });
    let err = std::thread::spawn(move || {
        let mut text = String::new();
        stderr.read_to_string(&mut text).map(|_| text)
    });
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!("`{program} {}` timed out", cli_args.join(" "));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = out
        .join()
        .map_err(|_| anyhow!("stdout reader panicked"))??;
    let stderr = err
        .join()
        .map_err(|_| anyhow!("stderr reader panicked"))??;
    if !status.success() {
        let message = [stderr.trim(), stdout.trim()]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or("no output");
        bail!("`{program} {}` failed: {message}", cli_args.join(" "));
    }
    Ok(stdout)
}

pub fn live(
    paths: &Paths,
    locked: &BTreeMap<String, LockedPlugin>,
    state: &State,
) -> Result<BTreeSet<(String, String)>> {
    let mut live = BTreeSet::new();
    for entry in locked.values() {
        let url = manifest::source_url(&entry.source)?;
        live.insert((crate::git::cache_key(&url), entry.commit.clone()));
    }
    for record in &state.installed {
        if let Some(key) = paths.store_live_key(&record.target) {
            live.insert(key);
        }
    }
    Ok(live)
}

#[derive(Serialize)]
pub struct Report {
    pub name: String,
    pub origin: &'static str,
    pub manifest: PathBuf,
    pub source: String,
    pub git_ref: Option<String>,
    pub plugin: String,
    pub locked: Option<LockedPlugin>,
    pub lock_matches: bool,
    #[serde(flatten)]
    pub selection: crate::info::Selection,
    pub agents: Vec<AgentReport>,
}

#[derive(Serialize)]
pub struct AgentReport {
    pub agent: Harness,
    pub available: bool,
    pub subdir: Option<String>,
    pub locked_subdir: Option<String>,
    pub content_path: Option<PathBuf>,
    pub content_available: bool,
    pub id: Option<String>,
    pub recorded_target: Option<PathBuf>,
    pub install_path: Option<PathBuf>,
    pub status: InstallStatus,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallStatus {
    Installed,
    NotInstalled,
    Outdated,
    Changed,
    Unavailable,
    Disabled,
    Stale,
}

impl InstallStatus {
    pub fn needs_sync(self) -> bool {
        matches!(self, Self::NotInstalled | Self::Outdated)
    }
}

impl fmt::Display for InstallStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Installed => "installed (owned)",
            Self::NotInstalled => "not installed",
            Self::Outdated => "installed from an older commit or folder (owned)",
            Self::Changed => "copy changed since skl made it",
            Self::Unavailable => "agent isn't installed",
            Self::Disabled => "excluded",
            Self::Stale => "installed but no longer selected (owned)",
        })
    }
}

fn readable(harness: Harness, dir: &Path) -> bool {
    harness.manifests().iter().any(|m| dir.join(m).is_file())
        || harness == Harness::ClaudeCode
            && ["skills", "agents", "commands"]
                .iter()
                .any(|folder| dir.join(folder).is_dir())
}

pub fn install_path(paths: &Paths, harness: Harness, record: &Installed) -> PathBuf {
    match harness {
        Harness::Cursor => local_dir(paths).join(&record.id),
        Harness::ClaudeCode | Harness::Codex => {
            marketplace_dir(paths, harness).join(record.id.split('@').next().unwrap_or_default())
        }
    }
}

pub fn report(
    paths: &Paths,
    active: &crate::profile::Active,
    plugin: &Plugin,
    lock: &crate::lock::Lock,
    state: &State,
) -> Result<Report> {
    let selection = crate::info::Selection::new(active, Some(&plugin.targets));
    let locked = lock.plugins.get(&plugin.name).cloned();
    let lock_matches = locked.as_ref().is_some_and(|e| e.matches(plugin));
    let mut agents = Vec::new();
    for harness in Harness::ALL {
        let selected = plugin.targets.agents.contains(&harness);
        let record = state.get(harness, &plugin.name);
        if !selected && record.is_none() {
            continue;
        }
        let locked_subdir = locked
            .as_ref()
            .filter(|_| lock_matches)
            .and_then(|e| e.subdirs.get(harness.id()).cloned());
        let content_path = locked
            .as_ref()
            .zip(locked_subdir.as_ref())
            .map(|(e, dir)| paths.store_dir(&plugin.repo.url, &e.commit, dir));
        let content_available = content_path
            .as_deref()
            .is_some_and(|dir| readable(harness, dir));
        let available = harness.available(paths)?;
        let install_path = record.map(|r| install_path(paths, harness, r));
        let status = agent_status(
            harness,
            selected && selection.enabled,
            available,
            record,
            content_path.as_deref(),
            install_path.as_deref(),
        );
        agents.push(AgentReport {
            agent: harness,
            available,
            subdir: plugin.subdir.get(harness).map(str::to_owned),
            locked_subdir,
            content_path,
            content_available,
            id: record.map(|r| r.id.clone()),
            recorded_target: record.map(|r| r.target.clone()),
            install_path,
            status,
        });
    }
    Ok(Report {
        name: plugin.name.clone(),
        origin: "plugin",
        manifest: paths.manifest(),
        source: plugin.repo.source.clone(),
        git_ref: plugin.repo.git_ref.clone(),
        plugin: plugin.plugin.clone(),
        locked,
        lock_matches,
        selection,
        agents,
    })
}

fn agent_status(
    harness: Harness,
    enabled: bool,
    available: bool,
    record: Option<&Installed>,
    content_path: Option<&Path>,
    install_path: Option<&Path>,
) -> InstallStatus {
    if !enabled {
        return if record.is_some() {
            InstallStatus::Stale
        } else {
            InstallStatus::Disabled
        };
    }
    if !available {
        return InstallStatus::Unavailable;
    }
    let Some(record) = record else {
        return InstallStatus::NotInstalled;
    };
    if harness == Harness::Cursor
        && record.digest.as_deref() != install_path.and_then(|p| digest(p).ok()).as_deref()
    {
        return if install_path.is_some_and(Path::exists) {
            InstallStatus::Changed
        } else {
            InstallStatus::NotInstalled
        };
    }
    if Some(record.target.as_path()) != content_path {
        InstallStatus::Outdated
    } else {
        InstallStatus::Installed
    }
}

impl Report {
    pub fn print(&self, paths: &Paths) {
        println!(
            "Plugin: {}\nManifest: {}\nSource: {}\nRef: {}",
            self.name,
            paths.tilde(&self.manifest),
            self.source,
            self.git_ref.as_deref().unwrap_or("default branch"),
        );
        if self.plugin != self.name {
            println!("Marketplace name: {}", self.plugin);
        }
        match &self.locked {
            Some(entry) => println!(
                "Pinned commit: {}\nLock: {}",
                entry.commit,
                if self.lock_matches {
                    "matches manifest"
                } else {
                    "stale (does not match manifest)"
                }
            ),
            None => println!("Lock: not locked"),
        }
        self.selection.print(false);
        for agent in &self.agents {
            let status = match agent.status {
                InstallStatus::Unavailable => agent.agent.absence(),
                status => status.to_string(),
            };
            match &agent.id {
                Some(id) => println!("Agent {}: {status} as {id}", agent.agent),
                None => println!("Agent {}: {status}", agent.agent),
            }
            let folder = match (&agent.locked_subdir, &agent.subdir) {
                (Some(dir), _) | (None, Some(dir)) => display_dir(dir),
                (None, None) => "from the marketplace",
            };
            println!("  Folder: {folder}");
            if let Some(path) = &agent.content_path {
                println!(
                    "  Content: {} ({})",
                    paths.tilde(path),
                    if agent.content_available {
                        "available"
                    } else {
                        "missing"
                    }
                );
            }
            if let Some(path) = &agent.install_path {
                println!("  Installed from: {}", paths.tilde(path));
            }
            if let Some(target) = agent
                .recorded_target
                .as_ref()
                .filter(|t| Some(*t) != agent.content_path.as_ref())
            {
                println!("  Recorded target: {}", paths.tilde(target));
            }
        }
    }
}
