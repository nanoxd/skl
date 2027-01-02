use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use toml::{Table, Value};

use crate::agents::{self, Agent};
use crate::paths::Paths;

/// Supported target operating systems in manifests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Macos,
    Linux,
}

impl Os {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "macos" => Ok(Self::Macos),
            "linux" => Ok(Self::Linux),
            _ => bail!("unknown operating system `{name}`: use `macos` or `linux`"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Macos => "macos",
            Self::Linux => "linux",
        }
    }
}

pub fn matches_os(os: &[Os]) -> bool {
    os.is_empty() || os.iter().any(|o| o.as_str() == std::env::consts::OS)
}

pub fn join_os(os: &[Os]) -> String {
    os.iter().map(|o| o.as_str()).collect::<Vec<_>>().join(", ")
}

/// The skills a machine should have, parsed from `skills.toml`.
pub struct Manifest {
    pub agents: Vec<Agent>,
    pub skills: Vec<Skill>,
    pub repositories: BTreeMap<String, crate::repositories::Repository>,
    pub apps: BTreeMap<String, crate::export::App>,
    pub plugins: Vec<crate::plugins::Plugin>,
}

impl Manifest {
    pub fn keeps_git_pin(&self, name: &str, active: &crate::profile::Active) -> bool {
        self.skills
            .iter()
            .any(|s| s.name == name && (!s.enabled(active) || matches!(s.origin, Origin::Git(_))))
    }

    pub fn all_agents(&self) -> impl Iterator<Item = &Agent> {
        self.agents
            .iter()
            .chain(self.skills.iter().flat_map(|s| &s.targets.agents))
    }
}

/// Manifest expanded with the members pinned in its lockfile.
pub struct Loaded {
    pub manifest: Manifest,
    pub lock: crate::lock::Lock,
}

impl Loaded {
    pub fn open(paths: &Paths) -> Result<Self> {
        Self::expand(paths, load(paths)?)
    }

    pub fn expand(paths: &Paths, mut manifest: Manifest) -> Result<Self> {
        let lock = crate::lock::Lock::load(&paths.lock())?;
        crate::repositories::append(paths, &mut manifest, &lock.repositories)?;
        crate::export::append(paths, &mut manifest, &lock.commands, &BTreeSet::new())?;
        Ok(Self { manifest, lock })
    }
}

/// Resolved installation settings shared by skills, app members and plugins.
#[derive(Clone)]
pub struct Targets<A = Agent> {
    pub agents: Vec<A>,
    pub profiles: Vec<String>,
    pub os: Vec<Os>,
}

impl<A> Targets<A> {
    pub fn enabled(&self, active: &crate::profile::Active) -> bool {
        matches_os(&self.os) && active.includes(&self.profiles)
    }
}

impl Targets<Agent> {
    pub(crate) fn parse(
        table: &mut Table,
        default_agents: &[Agent],
        paths: &Paths,
    ) -> Result<Self> {
        let agents = match table.remove("agents") {
            Some(value) => agent_list(&value, paths)?,
            None => default_agents.to_vec(),
        };
        Ok(Self {
            agents,
            os: parse_os(table)?,
            profiles: parse_profiles(table)?,
        })
    }
}

pub fn strings(table: &mut Table, key: &str) -> Result<Vec<String>> {
    match table.remove(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) if !items.is_empty() => items
            .into_iter()
            .map(|item| match item {
                Value::String(s) => Ok(s),
                _ => bail!("`{key}` must be an array of strings"),
            })
            .collect(),
        Some(_) => bail!("`{key}` must be a non-empty array of strings"),
    }
}

pub(crate) fn parse_os(table: &mut Table) -> Result<Vec<Os>> {
    let mut names = Vec::new();
    for raw in strings(table, "os")? {
        let os = Os::parse(&raw)?;
        if !names.contains(&os) {
            names.push(os);
        }
    }
    Ok(names)
}

pub(crate) fn parse_profiles(table: &mut Table) -> Result<Vec<String>> {
    let profiles = strings(table, "profiles")?;
    for name in &profiles {
        crate::profile::validate(name)?;
    }
    Ok(profiles)
}

pub(crate) fn parse_timeout(table: &mut Table) -> Result<Option<u64>> {
    match table.remove("timeout") {
        None => Ok(None),
        Some(Value::Integer(n)) if (1..=300).contains(&n) => {
            Ok(Some(u64::try_from(n).context("invalid timeout")?))
        }
        Some(_) => bail!("timeout must be an integer from 1 to 300 seconds"),
    }
}

pub(crate) fn take_non_empty_str(table: &mut Table, key: &str) -> Result<Option<String>> {
    match table.remove(key) {
        None => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s)),
        Some(_) => bail!("`{key}` must be a non-empty string"),
    }
}

pub struct Skill {
    pub name: String,
    pub origin: Origin,
    pub targets: Targets,
    pub group: Option<String>,
}

impl Skill {
    pub fn missing_links(&self) -> impl Iterator<Item = (&str, PathBuf)> {
        self.targets.agents.iter().filter_map(|agent| {
            let link = agent.dir.join(&self.name);
            (!(link.is_symlink() && link.join("SKILL.md").is_file()))
                .then_some((agent.id.as_str(), link))
        })
    }

    pub fn enabled(&self, active: &crate::profile::Active) -> bool {
        self.targets.enabled(active)
    }
}

pub enum Origin {
    Git(GitOrigin),
    Local(PathBuf),
    App(PathBuf),
    OptionalLocal(PathBuf),
    Command(CommandOrigin),
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandOrigin {
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_command: Option<Vec<String>>,
    pub timeout: u64,
}

impl CommandOrigin {
    pub fn program(&self) -> Result<&str> {
        self.command
            .first()
            .map(String::as_str)
            .context("command requires an executable")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GitSource {
    pub source: String,
    pub url: String,
    pub git_ref: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GitOrigin {
    pub repo: GitSource,
    pub subdir: Option<String>,
    pub scope: Option<String>,
}

pub fn load(paths: &Paths) -> Result<Manifest> {
    let path = paths.manifest();
    let text = fs::read_to_string(&path).with_context(|| {
        format!(
            "no manifest at {}: create it or run `skl add`",
            paths.tilde(&path)
        )
    })?;
    parse(&text, paths).with_context(|| format!("invalid manifest {}", paths.tilde(&path)))
}

pub fn parse(text: &str, paths: &Paths) -> Result<Manifest> {
    let mut table: Table = toml::from_str(text)?;
    let default_agents = match table.remove("agents") {
        Some(value) => agent_list(&value, paths)?,
        None => agents::DEFAULT
            .iter()
            .map(|id| agents::resolve(id, paths))
            .collect::<Result<_>>()?,
    };
    desugar_xcode(&mut table)?;
    let crate::repositories::Declared {
        groups: repositories,
        apps,
        skills,
        members,
    } = crate::repositories::parse(&mut table, &default_agents, paths)?;
    let plugins = crate::plugins::parse(table.remove("plugins"), &default_agents, paths)?;
    if let Some(key) = table.keys().next() {
        bail!("unknown key `{key}`");
    }

    let mut parsed = Vec::with_capacity(skills.len());
    for (name, value) in skills {
        validate_name(&name)?;
        let mut skill = parse_skill(&name, value, &default_agents, paths)
            .with_context(|| format!("skill `{name}`"))?;
        if let Some((alias, scope)) = members.get(&name) {
            skill.group = Some(alias.clone());
            if let Origin::Git(origin) = &mut skill.origin {
                origin.scope = scope.clone();
            }
        }
        parsed.push(skill);
    }
    if let Some(plugin) = plugins
        .iter()
        .find(|p| parsed.iter().any(|s| s.name == p.name))
    {
        bail!(
            "`{}` is both a skill and a plugin: rename the plugin entry and set `plugin = \"{}\"`",
            plugin.name,
            plugin.plugin
        );
    }
    Ok(Manifest {
        agents: default_agents,
        skills: parsed,
        repositories,
        apps,
        plugins,
    })
}

fn desugar_xcode(table: &mut Table) -> Result<()> {
    let Some(value) = table.remove("xcode") else {
        return Ok(());
    };
    let Value::Table(mut config) = value else {
        bail!("`xcode` must be a table")
    };
    if !matches!(
        config.get("skills"),
        Some(Value::String(_) | Value::Array(_))
    ) {
        bail!("set `xcode.skills` to `\"*\"` or an array of names");
    }
    if let Some(key) = config.keys().find(|k| {
        !matches!(
            k.as_str(),
            "skills" | "exclude" | "agents" | "profiles" | "os"
        )
    }) {
        bail!("unknown xcode key `{key}`");
    }
    config.insert("app".into(), Value::String(crate::export::XCODE.into()));
    for key in crate::repositories::TABLES {
        if let Some(Value::Table(declared)) = table.get(key)
            && declared.contains_key(crate::export::XCODE)
        {
            bail!("declare Xcode once: `[xcode]` and `[{key}.xcode]` both exist");
        }
    }
    let Value::Table(declarations) = table
        .entry("sources")
        .or_insert_with(|| Value::Table(Table::new()))
    else {
        bail!("`sources` must be a table")
    };
    declarations.insert(crate::export::XCODE.into(), Value::Table(config));
    Ok(())
}

fn parse_skill(name: &str, value: Value, default_agents: &[Agent], paths: &Paths) -> Result<Skill> {
    let (source, mut table) = match value {
        Value::String(source) => (Some(source), Table::new()),
        Value::Table(mut table) => (take_non_empty_str(&mut table, "source")?, table),
        _ => bail!("expected a source string or a table"),
    };
    let local = take_non_empty_str(&mut table, "path")?;
    let git_ref = take_non_empty_str(&mut table, "ref")?;
    let subdir = take_non_empty_str(&mut table, "subdir")?;
    let command = parse_argv(table.remove("command"), "command")?;
    let version_command = parse_argv(table.remove("version-command"), "version-command")?;
    let timeout = parse_timeout(&mut table)?;
    let optional = match table.remove("optional") {
        None => false,
        Some(Value::Boolean(value)) if local.is_some() => value,
        Some(_) => bail!("optional is a boolean for path skills only"),
    };
    if command.is_none() && (version_command.is_some() || timeout.is_some()) {
        bail!("version-command and timeout require command");
    }
    let targets = Targets::parse(&mut table, default_agents, paths)?;
    if let Some(key) = table.keys().next() {
        bail!("unknown key `{key}`");
    }
    let origin = match (source, local, command) {
        (Some(source), None, None) => git_origin(source, git_ref, subdir)?,
        (None, Some(local), None) => {
            if git_ref.is_some() || subdir.is_some() {
                bail!("`ref` and `subdir` only apply to `source`");
            }
            let dir = paths.expand(&local);
            if optional {
                Origin::OptionalLocal(dir)
            } else {
                Origin::Local(dir)
            }
        }
        (None, None, Some(command)) => {
            if git_ref.is_some() || subdir.is_some() {
                bail!("ref and subdir only apply to Git sources");
            }
            Origin::Command(CommandOrigin {
                command,
                version_command,
                timeout: timeout.unwrap_or(30),
            })
        }
        _ => bail!("set exactly one of `source`, `path` or `command`"),
    };
    Ok(Skill {
        name: name.into(),
        origin,
        targets,
        group: None,
    })
}

fn git_origin(source: String, git_ref: Option<String>, subdir: Option<String>) -> Result<Origin> {
    let url = source_url(&source)?;
    let subdir = match subdir {
        Some(dir) if dir == "." => Some(String::new()),
        Some(dir) => directory(&dir)?,
        None => None,
    };
    Ok(Origin::Git(GitOrigin {
        repo: GitSource {
            source,
            url,
            git_ref,
        },
        subdir,
        scope: None,
    }))
}

/// A repository directory as written in the manifest, without surrounding slashes.
pub fn directory(dir: &str) -> Result<Option<String>> {
    let dir = dir.trim_matches('/');
    if dir.is_empty() || dir == "." {
        return Ok(None);
    }
    if !crate::paths::is_valid_subdir(dir) {
        bail!("`subdir` must stay inside the repository");
    }
    Ok(Some(dir.to_owned()))
}

/// `owner/repo` means GitHub. URLs, scp-style addresses and absolute paths pass through.
pub fn source_url(source: &str) -> Result<String> {
    if source.contains("://") || source.starts_with("git@") || source.starts_with('/') {
        return Ok(source.into());
    }
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    if let Some((owner, repo)) = source.split_once('/')
        && valid(owner)
        && valid(repo)
    {
        return Ok(format!("https://github.com/{source}.git"));
    }
    bail!("`{source}` is not owner/repo, a git URL, or an absolute path")
}

pub fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    ensure!(
        ok,
        "`{name}` is not a valid skill name: use letters, digits, `-`, `_` and `.`"
    );
    Ok(())
}

pub fn agent_list(value: &Value, paths: &Paths) -> Result<Vec<Agent>> {
    let Value::Array(items) = value else {
        bail!("`agents` must be an array of strings")
    };
    let mut agents = Vec::with_capacity(items.len());
    for item in items {
        let Value::String(id) = item else {
            bail!("`agents` must be an array of strings")
        };
        let agent = agents::resolve(id, paths)?;
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    Ok(agents)
}

pub(crate) fn parse_argv(value: Option<Value>, key: &str) -> Result<Option<Vec<String>>> {
    let Some(value) = value else { return Ok(None) };
    let Value::Array(items) = value else {
        bail!("{key} must be an argv array")
    };
    let args = items
        .into_iter()
        .map(|v| match v {
            Value::String(s) if !s.contains('\0') => Ok(s),
            _ => bail!("{key} must contain strings without NUL bytes"),
        })
        .collect::<Result<Vec<_>>>()?;
    let program = args
        .first()
        .filter(|s| !s.is_empty() && *s != "{output}")
        .with_context(|| format!("{key} requires an executable"))?;
    if program.contains('/') && !std::path::Path::new(program).is_absolute() {
        bail!("{key} executable must be absolute or a name on PATH");
    }
    if key == "version-command" && args.iter().any(|s| s.contains("{output}")) {
        bail!("version-command cannot use {{output}}");
    }
    if args
        .iter()
        .any(|s| s.contains("{output}") && s != "{output}")
    {
        bail!("{{output}} must occupy a whole argument");
    }
    Ok(Some(args))
}
