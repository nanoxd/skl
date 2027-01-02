//! Declared sources (`[sources.<alias>]`) and persistent wildcard discovery.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use crate::agents::Agent;
use crate::export::{App, Preset};
use crate::git::Git;
use crate::manifest::{self, GitOrigin, GitSource, Manifest, Origin, Skill, Targets};
use crate::paths::Paths;

/// The tables that declare sources. `[repositories]` is the name 0.2.0 published.
pub const TABLES: [&str; 2] = ["sources", "repositories"];

pub struct Repository {
    pub alias: String,
    pub repo: GitSource,
    /// The `subdir` that discovery and name lookups stay beneath.
    pub scope: Option<String>,
    pub targets: Targets,
    overrides: BTreeSet<String>,
    excluded: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    /// The Git source, or empty for an app source.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// The directory discovery was limited to, if the source sets `subdir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdir: Option<String>,
    /// The command whose export an app source's coverage came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<manifest::CommandOrigin>,
    /// Complete name-to-directory snapshot from the last successful discovery.
    pub members: BTreeMap<String, String>,
}

impl Repository {
    pub fn enabled(&self, active: &crate::profile::Active) -> bool {
        self.targets.enabled(active)
    }

    pub fn matches_coverage(&self, coverage: &Coverage) -> bool {
        self.repo.source == coverage.source
            && self.repo.git_ref == coverage.git_ref
            && self.scope == coverage.subdir
    }

    pub fn member_skill(&self, name: &str, subdir: String) -> Skill {
        Skill {
            name: name.to_owned(),
            origin: Origin::Git(GitOrigin {
                repo: self.repo.clone(),
                subdir: Some(subdir),
                scope: self.scope.clone(),
            }),
            targets: self.targets.clone(),
            group: Some(self.alias.clone()),
        }
    }
}

/// A source declaration as written, for commands that edit the manifest.
pub struct Declaration {
    pub alias: String,
    /// The Git source, or None for an app source.
    pub source: Option<String>,
    pub git_ref: Option<String>,
    /// The directory a Git source's lookups stay beneath.
    pub subdir: Option<String>,
    /// The export command of an app source.
    pub producer: Option<manifest::CommandOrigin>,
    pub selection: Selection,
    /// The `agents`, `os` and `profiles` defaults as written.
    pub defaults: BTreeMap<String, BTreeSet<String>>,
}

pub enum Selection {
    /// No `skills` key: skills join through `source = "alias"` entries.
    Alias,
    List(Vec<String>),
    Wildcard {
        exclude: Vec<String>,
    },
}

impl Declaration {
    /// Whether the manifest selects `name` through this declaration's own list.
    /// Wildcard membership counts only when cached for this source and ref.
    pub fn selects(&self, name: &str, coverage: &BTreeMap<String, Coverage>) -> bool {
        match &self.selection {
            Selection::Alias => false,
            Selection::List(names) => names.iter().any(|n| n == name),
            Selection::Wildcard { exclude } => {
                !exclude.iter().any(|n| n == name) && self.covers(name, coverage)
            }
        }
    }

    /// Whether this declaration's current coverage lists `name`.
    pub fn covers(&self, name: &str, coverage: &BTreeMap<String, Coverage>) -> bool {
        coverage.get(&self.alias).is_some_and(|c| {
            let current = match &self.producer {
                Some(producer) => c.source.is_empty() && c.producer.as_ref() == Some(producer),
                None => {
                    self.source.as_ref() == Some(&c.source)
                        && c.git_ref == self.git_ref
                        && c.subdir == self.subdir
                }
            };
            current && c.members.contains_key(name)
        })
    }
}

/// A declared source's table, including the `[xcode]` shorthand.
pub fn declaration_mut<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    alias: &str,
) -> Option<&'a mut dyn toml_edit::TableLike> {
    if alias == crate::export::XCODE && doc.contains_key("xcode") {
        return doc.get_mut("xcode")?.as_table_like_mut();
    }
    let table = TABLES
        .into_iter()
        .find(|table| doc.get(table).and_then(|t| t.get(alias)).is_some())?;
    doc.get_mut(table)?
        .as_table_like_mut()?
        .get_mut(alias)?
        .as_table_like_mut()
}

/// The declared source a `[skills]` entry refers to: `source = "alias"`, the string
/// form `"alias"`, or the older `repository = "alias"`.
pub fn reference(entry: &toml_edit::Item) -> Option<&str> {
    fn alias(item: Option<&toml_edit::Item>) -> Option<&str> {
        item.and_then(toml_edit::Item::as_str)
            .filter(|s| manifest::validate_name(s).is_ok())
    }
    match entry.as_table_like() {
        Some(table) => alias(table.get("repository")).or_else(|| alias(table.get("source"))),
        None => alias(Some(entry)),
    }
}

fn producer_from_edit(group: &dyn toml_edit::TableLike) -> Option<manifest::CommandOrigin> {
    let timeout = group
        .get("timeout")
        .and_then(toml_edit::Item::as_integer)
        .and_then(|n| u64::try_from(n).ok());
    if let Some(app) = group.get("app").and_then(toml_edit::Item::as_str) {
        return Some(Preset::named(app).ok()?.producer(timeout));
    }
    let argv = |key: &str| -> Option<Vec<String>> {
        group
            .get(key)?
            .as_array()?
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    Some(manifest::CommandOrigin {
        command: argv("command")?,
        version_command: argv("version-command"),
        timeout: timeout.unwrap_or(30),
    })
}

/// Source declarations in manifest order. Malformed ones are skipped; manifest
/// validation reports them.
pub fn declarations(doc: &toml_edit::DocumentMut) -> Vec<Declaration> {
    let strings = |item: &toml_edit::Item| -> Option<Vec<String>> {
        Some(
            item.as_array()?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
        )
    };
    let shorthand = doc
        .get("xcode")
        .and_then(toml_edit::Item::as_table_like)
        .map(|table| (crate::export::XCODE, table, true));
    let declared = TABLES
        .into_iter()
        .filter_map(|table| doc.get(table)?.as_table_like())
        .flat_map(|table| table.iter())
        .filter_map(|(alias, item)| Some((alias, item.as_table_like()?, false)));
    declared
        .chain(shorthand)
        .filter_map(|(alias, group, xcode)| {
            let selection = match group.get("skills") {
                None => Selection::Alias,
                Some(skills) if skills.as_str() == Some("*") => Selection::Wildcard {
                    exclude: group.get("exclude").and_then(strings).unwrap_or_default(),
                },
                Some(skills) => Selection::List(strings(skills)?),
            };
            let defaults = ["agents", "os", "profiles"]
                .into_iter()
                .filter_map(|key| {
                    let values = strings(group.get(key)?)?;
                    Some((key.to_owned(), values.into_iter().collect()))
                })
                .collect();
            let source = group
                .get("source")
                .and_then(toml_edit::Item::as_str)
                .map(str::to_owned);
            let producer = if xcode {
                Some(Preset::Xcode.producer(None))
            } else if source.is_none() {
                Some(producer_from_edit(group)?)
            } else {
                None
            };
            Some(Declaration {
                alias: alias.to_owned(),
                source,
                git_ref: group
                    .get("ref")
                    .and_then(toml_edit::Item::as_str)
                    .map(str::to_owned),
                subdir: group
                    .get("subdir")
                    .and_then(toml_edit::Item::as_str)
                    .and_then(|dir| manifest::directory(dir).ok().flatten()),
                producer,
                selection,
                defaults,
            })
        })
        .collect()
}

/// Whether two manifest sources name one repository. GitHub shorthand, HTTPS and
/// SSH addresses are equivalent, ignoring case and a `.git` suffix.
pub fn same_repository(a: &str, b: &str) -> bool {
    let key = |source: &str| {
        let url = manifest::source_url(source).ok()?;
        let url = url.trim_end_matches('/');
        for prefix in [
            "https://github.com/",
            "http://github.com/",
            "ssh://git@github.com/",
            "git@github.com:",
        ] {
            if let Some(path) = url.strip_prefix(prefix) {
                let path = path.strip_suffix(".git").unwrap_or(path);
                return Some(format!("github.com/{}", path.to_ascii_lowercase()));
            }
        }
        Some(url.to_owned())
    };
    key(a).is_some_and(|a| Some(a) == key(b))
}

/// Keeps a member's name in one place: its source's list while its entry only
/// names the source, otherwise its own `[skills]` entry.
pub fn settle(doc: &mut toml_edit::DocumentMut, name: &str, coverage: &BTreeMap<String, Coverage>) {
    let Some(entry) = doc.get("skills").and_then(|skills| skills.get(name)) else {
        return;
    };
    let Some(alias) = reference(entry).map(str::to_owned) else {
        return;
    };
    let reference_only = entry.is_str() || entry.as_table_like().is_some_and(|t| t.len() == 1);
    let selected = declarations(doc).iter().any(|d| {
        d.alias == alias
            && matches!(&d.selection, Selection::Wildcard { exclude } if !exclude.iter().any(|n| n == name))
            && d.covers(name, coverage)
    });
    if reference_only && selected {
        remove_skill_entry(doc, name);
        return;
    }
    let Some(list) = declaration_mut(doc, &alias)
        .and_then(|group| group.get_mut("skills"))
        .and_then(toml_edit::Item::as_array_mut)
    else {
        if reference_only
            && let Some(value) = doc
                .get_mut("skills")
                .and_then(|skills| skills.get_mut(name))
                .and_then(toml_edit::Item::as_value_mut)
            && !value.is_str()
        {
            let decor = value.decor().clone();
            *value = alias.as_str().into();
            *value.decor_mut() = decor;
        }
        return;
    };
    if !reference_only {
        remove_name(list, name);
        return;
    }
    if !list.iter().any(|v| v.as_str() == Some(name)) {
        insert_name(list, name);
    }
    remove_skill_entry(doc, name);
}

fn remove_skill_entry(doc: &mut toml_edit::DocumentMut, name: &str) {
    if let Some(skills) = doc
        .get_mut("skills")
        .and_then(toml_edit::Item::as_table_like_mut)
    {
        skills.remove(name);
    }
}

fn gap(array: &toml_edit::Array, index: usize) -> String {
    match array.get(index) {
        Some(value) => value.decor().prefix().and_then(|p| p.as_str()),
        None => array.trailing().as_str(),
    }
    .unwrap_or_default()
    .to_owned()
}

fn set_gap(array: &mut toml_edit::Array, index: usize, gap: String) {
    match array.get_mut(index) {
        Some(value) => value.decor_mut().set_prefix(gap),
        None => array.set_trailing(gap),
    }
}

/// Inserts a name in order when the list is already sorted, otherwise last,
/// matching the surrounding whitespace and comments.
pub fn insert_name(array: &mut toml_edit::Array, name: &str) {
    let names: Vec<_> = array.iter().filter_map(toml_edit::Value::as_str).collect();
    let sorted = names.len() == array.len() && names.is_sorted();
    let index = if sorted {
        names.partition_point(|n| *n < name)
    } else {
        array.len()
    };
    let mut value = toml_edit::Value::from(name);
    let first = gap(array, 0);
    if let Some(at) = first.rfind('\n') {
        let indent = if array.is_empty() {
            "  "
        } else {
            first.get(at + 1..).unwrap_or("  ")
        };
        let next = gap(array, index);
        let prefix = match next.split_once('\n') {
            Some((line, above)) => {
                let prefix = format!("{line}\n{indent}");
                set_gap(array, index, format!("\n{above}"));
                prefix
            }
            None => format!("\n{indent}"),
        };
        value.decor_mut().set_prefix(prefix);
    } else if !array.is_empty() {
        if index == 0 {
            set_gap(array, 0, " ".into());
        }
        value
            .decor_mut()
            .set_prefix(if index == 0 { first } else { " ".into() });
    }
    value.decor_mut().set_suffix("");
    array.insert_formatted(index, value);
}

/// Removes every occurrence of a name with its own line and the comments above it.
pub fn remove_name(array: &mut toml_edit::Array, name: &str) -> bool {
    let mut removed = false;
    loop {
        let found = array.iter().position(|v| v.as_str() == Some(name));
        let Some(index) = found else { break };
        let gone = gap(array, index);
        array.remove(index);
        let next = gap(array, index);
        let kept = match (gone.split_once('\n'), next.split_once('\n')) {
            (Some((line, _)), Some((_, above))) => format!("{line}\n{above}"),
            _ if index == 0 => gone,
            _ => next,
        };
        set_gap(array, index, kept);
        removed = true;
    }
    if removed && array.is_empty() {
        array.set_trailing("");
        array.set_trailing_comma(false);
    }
    removed
}

/// Each `[skills]` entry a declared Git source provides, with that source's alias
/// and lookup scope.
pub type Members = BTreeMap<String, (String, Option<String>)>;

/// Wildcard Git sources, app sources, and the members of the other Git sources.
pub struct Declared {
    pub groups: BTreeMap<String, Repository>,
    pub apps: BTreeMap<String, App>,
    pub skills: Table,
    pub members: Members,
}

struct GitDeclaration {
    group: Repository,
    defaults: Table,
    selection: Option<Vec<String>>,
}

/// Expand selected lists and alias references before normal skill validation.
/// Wildcard groups are expanded later from discovery or lock coverage.
pub fn parse(table: &mut Table, agents: &[Agent], paths: &Paths) -> Result<Declared> {
    let declarations = collect_declarations(table)?;
    let mut skills = match table.remove("skills") {
        None => Table::new(),
        Some(Value::Table(value)) => value,
        Some(_) => bail!("`skills` must be a table"),
    };
    let mut groups = BTreeMap::new();
    let mut apps = BTreeMap::new();
    for (alias, value) in declarations {
        manifest::validate_name(&alias)?;
        let Value::Table(mut defaults) = value else {
            bail!("source `{alias}` must be a table")
        };
        let (selection, excluded) = parse_selection(&alias, &mut defaults)?;
        if defaults.contains_key("command") || defaults.contains_key("app") {
            let app = app_repository(defaults, selection, excluded, agents, paths)
                .with_context(|| format!("source `{alias}`"))?;
            apps.insert(alias, app);
            continue;
        }
        let repo = parse_git_repository(&alias, &mut defaults, excluded, agents, paths)?;
        groups.insert(
            alias,
            GitDeclaration {
                group: repo,
                defaults,
                selection,
            },
        );
    }
    let members = expand_members(&mut skills, &mut groups, &mut apps, paths)?;
    let groups = groups
        .into_iter()
        .filter_map(|(alias, decl)| decl.selection.is_none().then_some((alias, decl.group)))
        .collect();
    Ok(Declared {
        groups,
        apps,
        skills,
        members,
    })
}

fn collect_declarations(table: &mut Table) -> Result<Table> {
    let mut declarations = Table::new();
    for key in TABLES {
        match table.remove(key) {
            None => {}
            Some(Value::Table(value)) => {
                for (alias, group) in value {
                    if declarations.insert(alias.clone(), group).is_some() {
                        bail!("declare source `{alias}` once, in `[sources]`");
                    }
                }
            }
            Some(_) => bail!("`{key}` must be a table"),
        }
    }
    Ok(declarations)
}

fn parse_name_list(alias: &str, key: &str, value: Value) -> Result<Vec<String>> {
    let Value::Array(values) = value else {
        bail!("source `{alias}` {key} must be an array of names");
    };
    let mut names = Vec::new();
    for value in values {
        let Value::String(name) = value else {
            bail!("source `{alias}` {key} must contain names");
        };
        manifest::validate_name(&name)?;
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Ok(names)
}

fn parse_selection(
    alias: &str,
    defaults: &mut Table,
) -> Result<(Option<Vec<String>>, BTreeSet<String>)> {
    let selection = defaults.remove("skills");
    let exclusions = defaults.remove("exclude");
    if exclusions.is_some() && selection != Some(Value::String("*".into())) {
        bail!("source `{alias}` exclude requires skills = \"*\"");
    }
    let excluded = match exclusions {
        None => BTreeSet::new(),
        Some(value) => parse_name_list(alias, "exclude", value)?
            .into_iter()
            .collect(),
    };
    let selection = match selection {
        None => Some(Vec::new()),
        Some(Value::String(value)) if value == "*" => None,
        Some(value @ Value::Array(_)) => Some(parse_name_list(alias, "skills", value)?),
        _ => bail!("source `{alias}` skills must be an array or \"*\""),
    };
    Ok((selection, excluded))
}

fn parse_git_repository(
    alias: &str,
    defaults: &mut Table,
    excluded: BTreeSet<String>,
    agents: &[Agent],
    paths: &Paths,
) -> Result<Repository> {
    if !defaults.contains_key("source") {
        bail!("source `{alias}` requires source, command or app")
    }
    let scope = match defaults.remove("subdir") {
        None => None,
        Some(Value::String(dir)) => {
            manifest::directory(&dir).with_context(|| format!("source `{alias}`"))?
        }
        Some(_) => bail!("source `{alias}` subdir must be a string"),
    };
    if defaults
        .keys()
        .any(|k| !matches!(k.as_str(), "source" | "ref" | "agents" | "profiles" | "os"))
    {
        bail!(
            "source `{alias}` only supports source, ref, subdir, skills, exclude, agents, profiles, and os"
        );
    }
    let mut probe = defaults.clone();
    let source = manifest::take_non_empty_str(&mut probe, "source")?
        .with_context(|| format!("source `{alias}` requires source, command or app"))?;
    let git_ref = manifest::take_non_empty_str(&mut probe, "ref")?;
    let url = manifest::source_url(&source)?;
    let targets = Targets::parse(&mut probe, agents, paths)?;
    Ok(Repository {
        alias: alias.to_owned(),
        repo: GitSource {
            source,
            url,
            git_ref,
        },
        scope,
        targets,
        overrides: BTreeSet::new(),
        excluded,
    })
}

fn expand_members(
    skills: &mut Table,
    groups: &mut BTreeMap<String, GitDeclaration>,
    apps: &mut BTreeMap<String, App>,
    paths: &Paths,
) -> Result<Members> {
    let mut app_members = Vec::new();
    let mut provided = Members::new();
    for (name, value) in skills.iter_mut() {
        let Some(alias) = skill_alias(name, value)? else {
            continue;
        };
        if value.is_str() {
            *value = Value::Table(Table::new());
        }
        let Value::Table(options) = value else {
            continue;
        };
        if options.remove("repository").is_none() {
            options.remove("source");
        }
        if options.contains_key("source") || options.contains_key("path") {
            bail!("skill `{name}` refers to source `{alias}`, so it can't also set source or path")
        }
        if let Some(app) = apps.get_mut(&alias) {
            app.overrides.insert(
                name.clone(),
                member_targets(name, options, &app.defaults, paths)?,
            );
            app_members.push(name.clone());
            continue;
        }
        let GitDeclaration { group, defaults, .. } = groups.get_mut(&alias).with_context(|| {
            format!(
                "skill `{name}` refers to unknown source `{alias}`: declare [sources.{alias}], or use owner/repo, a git URL, or an absolute path"
            )
        })?;
        let mut merged = defaults.clone();
        merged.extend(options.clone());
        *options = merged;
        group.overrides.insert(name.clone());
        provided.insert(name.clone(), (alias, group.scope.clone()));
    }
    for (
        alias,
        GitDeclaration {
            group,
            defaults,
            selection,
        },
    ) in groups.iter()
    {
        let Some(names) = selection else { continue };
        for name in names {
            if group.overrides.contains(name) {
                continue;
            }
            if skills
                .insert(name.clone(), Value::Table(defaults.clone()))
                .is_some()
            {
                let other = match provided.get(name) {
                    Some((other, _)) => format!("source `{other}`"),
                    None => "the `[skills]` entry".into(),
                };
                bail!(
                    "source `{alias}` skill `{name}` conflicts with another declaration, {other}; keep one, or write {name} = {{ source = \"{alias}\", ... }} to customize this source's copy"
                );
            }
            provided.insert(name.clone(), (alias.clone(), group.scope.clone()));
        }
    }
    // App members are added once their app's export is known.
    for name in app_members {
        skills.remove(&name);
    }
    Ok(provided)
}

fn skill_alias(name: &str, value: &Value) -> Result<Option<String>> {
    match value {
        Value::String(alias) if manifest::validate_name(alias).is_ok() => Ok(Some(alias.clone())),
        Value::Table(options) => match (options.get("repository"), options.get("source")) {
            (Some(Value::String(alias)), _) => Ok(Some(alias.clone())),
            (Some(_), _) => bail!("skill `{name}` repository must be an alias"),
            (None, Some(Value::String(alias))) if manifest::validate_name(alias).is_ok() => {
                Ok(Some(alias.clone()))
            }
            _ => Ok(None),
        },
        _ => Ok(None),
    }
}

/// An app source: `command` exports skills into `{output}`, or `app` names an
/// app skl knows, such as Xcode.
fn app_repository(
    mut defaults: Table,
    skills: Option<Vec<String>>,
    exclude: BTreeSet<String>,
    agents: &[Agent],
    paths: &Paths,
) -> Result<App> {
    if let Some(key) = defaults.keys().find(|k| {
        !matches!(
            k.as_str(),
            "command" | "version-command" | "timeout" | "app" | "agents" | "profiles" | "os"
        )
    }) {
        bail!(
            "unknown key `{key}`: app sources support app, command, version-command, timeout, skills, exclude, agents, profiles, and os"
        );
    }
    let preset = match defaults.remove("app") {
        None => None,
        Some(Value::String(name)) => Some(Preset::named(&name)?),
        Some(_) => bail!("`app` must be a name"),
    };
    let timeout = manifest::parse_timeout(&mut defaults)?;
    let producer = if let Some(preset) = preset {
        if defaults.contains_key("command") || defaults.contains_key("version-command") {
            bail!("set either `app` or `command`, not both");
        }
        preset.producer(timeout)
    } else {
        let command = manifest::parse_argv(defaults.remove("command"), "command")?
            .context("an app source sets `command` or `app`")?;
        if !command.iter().any(|arg| arg == "{output}") {
            bail!("`command` must export skills into the `{{output}}` directory");
        }
        let version_command =
            manifest::parse_argv(defaults.remove("version-command"), "version-command")?;
        manifest::CommandOrigin {
            command,
            version_command,
            timeout: timeout.unwrap_or(30),
        }
    };
    let mut targets = Targets::parse(&mut defaults, agents, paths)?;
    if let Some(preset) = preset
        && targets.os.is_empty()
    {
        targets.os.push(preset.os());
    }
    Ok(App {
        producer,
        preset,
        skills,
        exclude,
        defaults: targets,
        overrides: BTreeMap::new(),
    })
}

/// The settings an app member overrides, inheriting the rest from its source.
fn member_targets(
    name: &str,
    options: &mut Table,
    defaults: &Targets,
    paths: &Paths,
) -> Result<Targets> {
    if let Some(key) = options
        .keys()
        .find(|k| !matches!(k.as_str(), "agents" | "profiles" | "os"))
    {
        bail!(
            "skill `{name}` comes from an app, so it can only override agents, profiles, and os, not `{key}`"
        );
    }
    let mut targets = defaults.clone();
    if let Some(value) = options.remove("agents") {
        targets.agents = manifest::agent_list(&value, paths)?;
    }
    if options.contains_key("os") {
        targets.os = manifest::parse_os(options)?;
    }
    if options.contains_key("profiles") {
        targets.profiles = manifest::parse_profiles(options)?;
    }
    Ok(targets)
}

pub fn discover(git: &Git, group: &Repository) -> Result<(Coverage, String)> {
    let commit = git.resolve(&group.repo.url, group.repo.git_ref.as_deref())?;
    let repo = git.ensure_commit(&group.repo.url, &commit)?;
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for candidate in git.candidates_under(&repo, &commit, group.scope.as_deref())? {
        manifest::validate_name(&candidate.name)?;
        found
            .entry(candidate.name)
            .or_default()
            .push(candidate.subdir);
    }
    let duplicates: Vec<_> = found.iter().filter(|(_, dirs)| dirs.len() > 1).collect();
    if let Some((name, dirs)) = duplicates.first() {
        let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();
        let others = match duplicates.len() {
            1 => String::new(),
            n => format!(" and {} other names", n - 1),
        };
        let within = match &group.scope {
            Some(scope) => format!(" under `{scope}`"),
            None => String::new(),
        };
        let hint = crate::git::parents(&dirs)
            .iter()
            .map(|dir| format!("subdir = \"{dir}\""))
            .collect::<Vec<_>>()
            .join(" or ");
        bail!(
            "ambiguous repository skill `{name}`{others}{within}: {}; limit source `{}` to one collection with {hint}, or select explicit skills with subdir instead of a wildcard",
            dirs.join(", "),
            group.alias,
        );
    }
    let members = found
        .into_iter()
        .filter_map(|(name, dirs)| Some((name, dirs.into_iter().next()?)))
        .collect();
    Ok((
        Coverage {
            source: group.repo.source.clone(),
            git_ref: group.repo.git_ref.clone(),
            subdir: group.scope.clone(),
            producer: None,
            members,
        },
        commit,
    ))
}

/// Explains names that two declarations both provide, with the change that keeps each copy.
pub fn conflict(
    paths: &Paths,
    manifest: &Manifest,
    alias: &str,
    location: Option<&str>,
    names: &[String],
    other: &Skill,
) -> anyhow::Error {
    let wildcard = |alias: &str| -> Option<bool> {
        if let Some(group) = manifest.repositories.get(alias) {
            return Some(!group.excluded.is_empty());
        }
        let app = manifest.apps.get(alias)?;
        app.skills.is_none().then_some(!app.exclude.is_empty())
    };
    let quoted = names
        .iter()
        .map(|n| format!("\"{n}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let exclude = |alias: &str, existing: bool| {
        if existing {
            format!("add {quoted} to the exclude list of source `{alias}`")
        } else {
            format!("add exclude = [{quoted}] to source `{alias}`")
        }
    };
    let listed = names
        .iter()
        .map(|n| format!("`{n}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let this = match location {
        Some(location) => format!("source `{alias}` ({location})"),
        None => format!("source `{alias}`"),
    };
    let other_location = match &other.origin {
        Origin::Git(origin) => Some(origin.repo.source.clone()),
        Origin::Command(origin) => origin.program().ok().map(str::to_owned),
        Origin::Local(dir) | Origin::OptionalLocal(dir) if other.group.is_none() => {
            Some(paths.tilde(dir))
        }
        _ => None,
    };
    let other_name = match &other.group {
        Some(group) => format!("source `{group}`"),
        None if names.len() == 1 => "the `[skills]` entry".into(),
        None => "`[skills]` entries".into(),
    };
    let that = match other_location {
        Some(location) if other.group.is_some() || names.len() == 1 => {
            format!("{other_name} ({location})")
        }
        _ => other_name.clone(),
    };
    let keep_other = match wildcard(alias) {
        Some(existing) => format!("keep {other_name}'s: {}", exclude(alias, existing)),
        None => format!("keep {other_name}'s: remove {listed} from source `{alias}`"),
    };
    let keep_this = match &other.group {
        Some(group) => match wildcard(group) {
            Some(existing) => format!("keep source `{alias}`'s: {}", exclude(group, existing)),
            None => format!("keep source `{alias}`'s: remove {listed} from source `{group}`"),
        },
        None => format!(
            "keep source `{alias}`'s: make each `[skills]` entry name the source instead, as in {} = \"{alias}\"",
            names.first().map_or("", String::as_str)
        ),
    };
    let (noun, verb) = if names.len() == 1 {
        ("skill", "conflicts")
    } else {
        ("skills", "conflict")
    };
    anyhow::anyhow!(
        "{noun} {listed} from {this} {verb} with another declaration, {that}. Keep one copy:\n  {keep_other}\n  {keep_this}"
    )
}

/// A skill name that a declared source shares with another declaration.
pub struct Clash<'a> {
    pub alias: String,
    pub location: Option<String>,
    pub name: String,
    pub other: &'a Skill,
}

/// Reports every name that a declared source shares with others, one message per pair.
pub fn conflicts(paths: &Paths, manifest: &Manifest, found: Vec<Clash<'_>>) -> Result<()> {
    let mut pairs: Vec<(Clash<'_>, Vec<String>)> = Vec::new();
    for clash in found {
        let pair = pairs.iter_mut().find(|(first, _)| {
            first.alias == clash.alias && first.other.group == clash.other.group
        });
        match pair {
            Some((_, names)) => names.push(clash.name),
            None => {
                let names = vec![clash.name.clone()];
                pairs.push((clash, names));
            }
        }
    }
    if pairs.is_empty() {
        return Ok(());
    }
    let messages: Vec<String> = pairs
        .iter()
        .map(|(clash, names)| {
            conflict(
                paths,
                manifest,
                &clash.alias,
                clash.location.as_deref(),
                names,
                clash.other,
            )
            .to_string()
        })
        .collect();
    bail!("{}", messages.join("\n"))
}

pub fn append(
    paths: &Paths,
    manifest: &mut Manifest,
    coverage: &BTreeMap<String, Coverage>,
) -> Result<()> {
    let mut members = Vec::new();
    for (alias, group) in &manifest.repositories {
        let Some(coverage) = coverage.get(alias) else {
            continue;
        };
        for (name, subdir) in &coverage.members {
            if !group.overrides.contains(name) && !group.excluded.contains(name) {
                members.push(group.member_skill(name, subdir.clone()));
            }
        }
    }
    append_members(paths, manifest, members)
}

pub fn append_members(paths: &Paths, manifest: &mut Manifest, members: Vec<Skill>) -> Result<()> {
    let mut seen: BTreeMap<_, _> = manifest.skills.iter().map(|s| (&s.name, s)).collect();
    let mut clashes = Vec::new();
    for skill in &members {
        if let Some(&other) = seen.get(&skill.name)
            && let Some(alias) = &skill.group
        {
            clashes.push(Clash {
                alias: alias.clone(),
                location: match &skill.origin {
                    Origin::Git(origin) => Some(origin.repo.source.clone()),
                    _ => None,
                },
                name: skill.name.clone(),
                other,
            });
        }
        seen.entry(&skill.name).or_insert(skill);
    }
    conflicts(paths, manifest, clashes)?;
    manifest.skills.extend(members);
    Ok(())
}

pub fn pending(
    manifest: &Manifest,
    coverage: &BTreeMap<String, Coverage>,
    active: &crate::profile::Active,
) -> Vec<String> {
    let mut pending = Vec::new();
    for (alias, group) in &manifest.repositories {
        if group.enabled(active)
            && !coverage
                .get(alias)
                .is_some_and(|entry| group.matches_coverage(entry))
        {
            pending.push(alias.clone());
        }
    }
    for (alias, app) in &manifest.apps {
        if app.skills.is_none() && app.enabled(active) && app.coverage(alias, coverage).is_none() {
            pending.push(alias.clone());
        }
    }
    pending
}

/// Remove wildcard-derived skills without allowing discovery to add them back.
pub fn exclude_removed(
    paths: &Paths,
    doc: &mut toml_edit::DocumentMut,
    coverage: &BTreeMap<String, Coverage>,
    names: &[String],
) -> Result<()> {
    manifest::parse(&doc.to_string(), paths)?;
    for name in names {
        manifest::validate_name(name)?;
        let declared = declarations(doc);
        let listed: Vec<_> = declared
            .iter()
            .filter(|d| matches!(&d.selection, Selection::List(names) if names.contains(name)))
            .map(|d| d.alias.clone())
            .collect();
        let direct = doc.get("skills").and_then(|v| v.get(name));
        let override_alias = direct.and_then(reference);
        let aliases: Vec<_> = declared
            .iter()
            .filter_map(|d| {
                let Selection::Wildcard { exclude } = &d.selection else {
                    return None;
                };
                let member = d.covers(name, coverage) && !exclude.contains(name);
                (member || override_alias == Some(d.alias.as_str())).then(|| d.alias.clone())
            })
            .collect();
        if direct.is_none() && aliases.is_empty() && listed.is_empty() {
            bail!("`{name}` isn't in the manifest; wildcard members require a previous `skl sync`");
        }
        remove_skill_entry(doc, name);
        for alias in listed {
            if let Some(list) = declaration_mut(doc, &alias)
                .and_then(|group| group.get_mut("skills"))
                .and_then(toml_edit::Item::as_array_mut)
            {
                remove_name(list, name);
            }
        }
        for alias in aliases {
            let group =
                declaration_mut(doc, &alias).context("source declarations must be tables")?;
            if group.get("exclude").is_none() {
                group.insert("exclude", toml_edit::value(toml_edit::Array::new()));
            }
            let excluded = group
                .get_mut("exclude")
                .and_then(toml_edit::Item::as_array_mut)
                .context("exclude must be an array")?;
            if !excluded.iter().any(|value| value.as_str() == Some(name)) {
                excluded.push(name.as_str());
            }
        }
    }
    manifest::parse(&doc.to_string(), paths)?;
    Ok(())
}
