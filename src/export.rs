//! App sources: skills exported by an installed app. Exports are
//! machine-generated snapshots, not reproducible git sources.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use crate::git;
use crate::lock::{CommandSkill, Provenance};
use crate::manifest::{self, CommandOrigin, Manifest, Origin, Os, Skill, Targets};
use crate::paths::{self, Paths};
use crate::repositories::Coverage;

pub const XCODE: &str = "xcode";

/// Apps skl knows how to export from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    Xcode,
}

impl Preset {
    pub fn named(name: &str) -> Result<Self> {
        match name {
            "xcode" => Ok(Self::Xcode),
            _ => bail!("unknown app `{name}`: use `xcode`, or set `command`"),
        }
    }

    pub fn producer(self, timeout: Option<u64>) -> CommandOrigin {
        let argv = |args: &[&str]| args.iter().map(|a| (*a).to_string()).collect();
        CommandOrigin {
            command: argv(&["xcrun", "agent", "skills", "export", "{output}"]),
            version_command: Some(argv(&["xcrun", "xcodebuild", "-version"])),
            timeout: timeout.unwrap_or(30),
        }
    }

    pub fn os(self) -> Os {
        Os::Macos
    }

    fn environment(self) -> &'static [&'static str] {
        &["DEVELOPER_DIR"]
    }

    /// `xcrun` exists on every Mac, including Command Line Tools-only installs,
    /// so ask it for Xcode's own build tool.
    fn installed(self) -> Result<bool> {
        let error = match crate::app::probe(
            &["xcrun".into(), "--find".into(), "xcodebuild".into()],
            self.environment(),
        ) {
            Ok(Some(_)) => return Ok(true),
            Ok(None) => return Ok(false),
            Err(error) => error,
        };
        if std::env::var_os("DEVELOPER_DIR").is_none() {
            match crate::app::probe(&["xcode-select".into(), "-p".into()], &[]) {
                Ok(Some(dir))
                    if Path::new(&dir) == Path::new("/Library/Developer/CommandLineTools") =>
                {
                    return Ok(false);
                }
                Err(err)
                    if err
                        .downcast_ref::<std::process::ExitStatus>()
                        .and_then(std::process::ExitStatus::code)
                        == Some(2) =>
                {
                    return Ok(false);
                }
                _ => {}
            }
        }
        Err(error).context("Xcode probe failed. Check DEVELOPER_DIR and xcode-select -p, then open Xcode to complete license and first-launch setup")
    }
}

/// A declared source whose skills an installed app's command exports.
pub struct App {
    pub producer: CommandOrigin,
    pub preset: Option<Preset>,
    pub skills: Option<Vec<String>>,
    pub exclude: BTreeSet<String>,
    pub defaults: Targets,
    pub overrides: BTreeMap<String, Targets>,
}

impl App {
    pub fn selects(&self, name: &str) -> bool {
        self.overrides.contains_key(name)
            || match &self.skills {
                None => !self.exclude.contains(name),
                Some(names) => names.iter().any(|n| n == name),
            }
    }

    pub fn targets(&self, name: &str) -> &Targets {
        self.overrides.get(name).unwrap_or(&self.defaults)
    }

    pub fn enabled(&self, active: &crate::profile::Active) -> bool {
        self.defaults.enabled(active) || self.overrides.values().any(|t| t.enabled(active))
    }

    pub fn is_empty(&self) -> bool {
        self.overrides.is_empty() && self.skills.as_ref().is_some_and(Vec::is_empty)
    }

    pub fn coverage<'a>(
        &self,
        alias: &str,
        coverage: &'a BTreeMap<String, Coverage>,
    ) -> Option<&'a Coverage> {
        coverage
            .get(alias)
            .filter(|c| c.source.is_empty() && c.producer.as_ref() == Some(&self.producer))
    }

    pub fn locked_names(&self, alias: &str, lock: &crate::lock::Lock) -> BTreeSet<String> {
        let mut names: BTreeSet<_> = self.names(alias, &lock.commands).into_iter().collect();
        if self.skills.is_none()
            && let Some(coverage) = self.coverage(alias, &lock.repositories)
        {
            names.extend(coverage.members.keys().filter(|n| self.selects(n)).cloned());
        }
        names
    }

    pub fn names(&self, alias: &str, entries: &BTreeMap<String, CommandSkill>) -> Vec<String> {
        let mut names = BTreeSet::new();
        names.extend(self.overrides.keys().cloned());
        names.extend(self.skills.iter().flatten().cloned());
        names.extend(
            entries
                .iter()
                .filter(|(_, e)| e.repository.as_deref() == Some(alias))
                .map(|(n, _)| n.clone()),
        );
        names.into_iter().filter(|n| self.selects(n)).collect()
    }
}

/// Where an app snapshot is cached. Version 2 locks kept Xcode content under `xcode/`.
pub fn stored(paths: &Paths, name: &str, entry: &CommandSkill) -> PathBuf {
    let current = crate::app::skill_dir(paths, name, entry);
    if !current.exists() && entry.repository.as_deref() == Some(XCODE) {
        let legacy = paths
            .store()
            .join("xcode")
            .join(&entry.snapshot.digest)
            .join(name);
        if legacy.exists() {
            return legacy;
        }
    }
    current
}

pub fn member<'a>(lock: &'a crate::lock::Lock, name: &str) -> Option<&'a CommandSkill> {
    lock.commands.get(name).filter(|e| e.repository.is_some())
}

pub fn append(
    paths: &Paths,
    manifest: &mut Manifest,
    entries: &BTreeMap<String, CommandSkill>,
    skip: &BTreeSet<String>,
) -> Result<()> {
    let mut members = Vec::new();
    for (alias, app) in &manifest.apps {
        if skip.contains(alias) {
            continue;
        }
        for name in app.names(alias, entries) {
            let dir = entries
                .get(&name)
                .filter(|e| e.repository.as_deref() == Some(alias.as_str()))
                .map_or_else(
                    || paths.store().join("commands/unavailable").join(&name),
                    |entry| stored(paths, &name, entry),
                );
            members.push(Skill {
                targets: app.targets(&name).clone(),
                name,
                origin: Origin::App(dir),
                group: Some(alias.clone()),
            });
        }
    }
    crate::repositories::append_members(paths, manifest, members)
}

const XCODE_UNREACHABLE: &str = "Xcode did not answer the skills export, so nothing was imported; skills already cached from Xcode, their links and lock entries are kept. \
`xcrun agent skills export` gets the skills from a running Xcode in your login session, and a longer `timeout` does not help while that Xcode cannot connect. \
Open the Xcode that `xcode-select -p` or DEVELOPER_DIR selects from the desktop, finish any setup or permission prompts, check that Settings > Intelligence > Model Context Protocol is on, and rerun this command";

fn xcode_unreachable(err: &anyhow::Error) -> bool {
    err.is::<crate::app::TimedOut>()
        || err.chain().any(|cause| {
            let text = cause.to_string();
            [
                "Could not connect to Xcode",
                "No running Xcode found",
                "did not connect back to mcpbridge",
            ]
            .iter()
            .any(|msg| text.contains(msg))
        })
}

pub struct Export {
    _stage: tempfile::TempDir,
    version: String,
    root: PathBuf,
    skills: BTreeMap<String, PathBuf>,
}

impl Export {
    pub fn run(app: &App) -> Result<Option<Self>> {
        let environment = app.preset.map_or(&[][..], Preset::environment);
        let installed = match app.preset {
            Some(preset) => preset.installed()?,
            None => crate::app::executable(app.producer.program()?)?.is_some(),
        };
        if !installed {
            return Ok(None);
        }
        let stage = tempfile::tempdir().context("creating export staging directory")?;
        let root = stage.path().join("output");
        let export = crate::app::export(&app.producer, stage.path(), &root, environment);
        if app.preset == Some(Preset::Xcode) {
            export.map_err(|err| {
                let help = if xcode_unreachable(&err) {
                    XCODE_UNREACHABLE
                } else {
                    "Xcode export failed. Check DEVELOPER_DIR and open the selected Xcode to finish license and first-launch setup"
                };
                err.context(help)
            })?;
        } else {
            export?;
        }
        if !fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir()) {
            bail!("the export command must create its {{output}} directory");
        }
        let version = crate::app::version(&app.producer, environment)?;
        let mut skills = BTreeMap::new();
        discover(&root, &mut skills)?;
        Ok(Some(Self {
            _stage: stage,
            version,
            root,
            skills,
        }))
    }

    pub fn coverage(&self, app: &App) -> Result<Coverage> {
        let mut members = BTreeMap::new();
        for (name, dir) in &self.skills {
            let relative = dir.strip_prefix(&self.root)?.to_string_lossy().into_owned();
            members.insert(name.clone(), relative);
        }
        Ok(Coverage {
            source: String::new(),
            git_ref: None,
            subdir: None,
            producer: Some(app.producer.clone()),
            members,
        })
    }

    pub fn install(
        &self,
        paths: &Paths,
        alias: &str,
        app: &App,
        old: &BTreeMap<String, CommandSkill>,
        manifest: &Manifest,
        update: Option<&Vec<String>>,
    ) -> Result<(BTreeMap<String, CommandSkill>, Vec<String>)> {
        let mut names: BTreeSet<String> = app.overrides.keys().cloned().collect();
        match &app.skills {
            None => names.extend(self.skills.keys().filter(|n| app.selects(n)).cloned()),
            Some(list) => names.extend(list.iter().cloned()),
        }
        if update.is_some_and(|names| !names.is_empty()) {
            names.extend(old.keys().filter(|n| app.selects(n)).cloned());
        }
        crate::repositories::conflicts(
            paths,
            manifest,
            names
                .iter()
                .filter_map(|name| {
                    let other = manifest.skills.iter().find(|s| &s.name == name)?;
                    Some(crate::repositories::Clash {
                        alias: alias.to_owned(),
                        location: None,
                        name: name.clone(),
                        other,
                    })
                })
                .collect(),
        )?;
        let mut entries = BTreeMap::new();
        let mut errors = Vec::new();
        for name in names {
            let previous = old
                .get(&name)
                .filter(|e| e.repository.as_deref() == Some(alias));
            if update.is_some_and(|names| !names.is_empty() && !names.contains(&name)) {
                if let Some(entry) = previous {
                    entries.insert(name, entry.clone());
                }
                continue;
            }
            match self.install_one(paths, alias, app, &name) {
                Ok(entry) => {
                    entries.insert(name, entry);
                }
                Err(err) => {
                    errors.push(format!("{name}: {err:#}"));
                    if let Some(entry) = previous {
                        entries.insert(name, entry.clone());
                    }
                }
            }
        }
        Ok((entries, errors))
    }

    fn install_one(
        &self,
        paths: &Paths,
        alias: &str,
        app: &App,
        name: &str,
    ) -> Result<CommandSkill> {
        let source = self.skills.get(name).with_context(|| {
            format!(
                "source `{alias}` no longer exports `{name}`; remove or rename it in the manifest"
            )
        })?;
        let skill_file = source.join("SKILL.md");
        let original = fs::read_to_string(&skill_file)?;
        let normalized = normalize_frontmatter(&original);
        if normalized != original {
            let permissions = fs::metadata(&skill_file)?.permissions();
            crate::write_atomic(&skill_file, normalized.as_bytes())?;
            fs::set_permissions(&skill_file, permissions)?;
        }
        let entry = CommandSkill {
            producer: app.producer.clone(),
            repository: Some(alias.to_owned()),
            snapshot: Provenance {
                version: self.version.clone(),
                digest: content_digest(source)?,
            },
        };
        let dest = crate::app::skill_dir(paths, name, &entry);
        if !dest.exists() {
            let parent = dest
                .parent()
                .context("snapshot destination has no parent")?;
            fs::create_dir_all(parent)?;
            let stage = tempfile::tempdir_in(parent)?;
            paths::copy_regular_tree(source, stage.path())?;
            fs::rename(stage.path(), &dest)?;
        }
        Ok(entry)
    }
}

fn discover(dir: &Path, found: &mut BTreeMap<String, PathBuf>) -> Result<()> {
    let skill = dir.join("SKILL.md");
    if let Ok(meta) = fs::symlink_metadata(&skill) {
        ensure!(meta.is_file(), "{} must be a regular file", skill.display());
        let text = fs::read_to_string(&skill)?;
        let name = git::frontmatter_name(&text).unwrap_or_else(|| paths::file_name(dir));
        manifest::validate_name(&name)?;
        if found.insert(name.clone(), dir.to_owned()).is_some() {
            bail!("the export contains two skills named `{name}`");
        }
        return Ok(());
    }
    for path in paths::sorted_children(dir)? {
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            discover(&path, found)?;
        } else if meta.file_type().is_symlink() {
            bail!("the export contains symlink {}", path.display());
        }
    }
    Ok(())
}

pub fn content_digest(root: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    hash_tree(root, root, &mut hash)?;
    Ok(paths::hex_bytes(hash.finalize()))
}

fn hash_tree(root: &Path, dir: &Path, hash: &mut Sha256) -> Result<()> {
    for path in paths::sorted_children(dir)? {
        let meta = fs::symlink_metadata(&path)?;
        let relative = path.strip_prefix(root)?.as_os_str().as_encoded_bytes();
        hash.update(u64::try_from(relative.len())?.to_le_bytes());
        hash.update(relative);
        hash.update(meta.permissions().mode().to_le_bytes());
        if meta.is_dir() {
            hash.update(b"dir");
            hash_tree(root, &path, hash)?;
        } else if meta.is_file() {
            hash.update(b"file");
            let bytes = fs::read(&path)?;
            hash.update(u64::try_from(bytes.len())?.to_le_bytes());
            hash.update(bytes);
        } else {
            bail!("unsupported file in exported skill: {}", path.display());
        }
    }
    Ok(())
}

/// Sort top-level frontmatter fields for stable digests; leave unfamiliar YAML alone.
pub(crate) fn normalize_frontmatter(text: &str) -> String {
    let Some((header, body)) = text
        .strip_prefix("---\n")
        .and_then(|r| r.split_once("\n---\n"))
    else {
        return text.into();
    };
    let mut fields = BTreeMap::<&str, String>::new();
    let mut key: Option<&str> = None;
    for line in header.split('\n') {
        if line.starts_with([' ', '\t']) || line.is_empty() {
            let Some(buf) = key.and_then(|k| fields.get_mut(k)) else {
                return text.into();
            };
            buf.push_str(line);
            buf.push('\n');
        } else {
            let Some((name, value)) = line.split_once(':') else {
                return text.into();
            };
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                || (!value.is_empty() && !value.starts_with(' '))
                || fields.contains_key(name)
            {
                return text.into();
            }
            fields.insert(name, format!("{line}\n"));
            key = Some(name);
        }
    }
    format!(
        "---\n{}---\n{body}",
        fields.into_values().collect::<String>()
    )
}

/// Self-contained exported files, including directory and executable permissions.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    nodes: BTreeMap<String, Node>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    mode: u32,
    bytes: Option<Vec<u8>>,
}

impl Snapshot {
    pub fn capture(root: &Path) -> Result<Self> {
        if !fs::symlink_metadata(root)?.is_dir() {
            bail!("app snapshot root must be a directory: {}", root.display());
        }
        fn visit(root: &Path, dir: &Path, nodes: &mut BTreeMap<String, Node>) -> Result<()> {
            for path in paths::sorted_children(dir)? {
                let meta = fs::symlink_metadata(&path)?;
                if meta.permissions().mode() & 0o7000 != 0 {
                    bail!("special permissions in app snapshot: {}", path.display());
                }
                if !meta.is_file() && !meta.is_dir() {
                    bail!("unsupported file in app snapshot: {}", path.display());
                }
                nodes.insert(
                    path.strip_prefix(root)?
                        .to_str()
                        .context("non-UTF8 snapshot path")?
                        .into(),
                    Node {
                        mode: meta.permissions().mode(),
                        bytes: meta.is_file().then(|| fs::read(&path)).transpose()?,
                    },
                );
                if meta.is_dir() {
                    visit(root, &path, nodes)?;
                }
            }
            Ok(())
        }
        let mut nodes = BTreeMap::new();
        visit(root, root, &mut nodes)?;
        Ok(Self { nodes })
    }

    fn materialize(&self, root: &Path) -> Result<()> {
        for (name, node) in &self.nodes {
            ensure!(
                node.mode & 0o7000 == 0,
                "special permissions in app snapshot"
            );
            if name.is_empty() || !paths::is_valid_subdir(name) {
                bail!("invalid app snapshot path `{name}`");
            }
            let path = root.join(name);
            if let Some(bytes) = &node.bytes {
                fs::write(&path, bytes)?;
            } else {
                fs::create_dir(&path)?;
            }
        }
        for (name, node) in self.nodes.iter().rev() {
            fs::set_permissions(root.join(name), fs::Permissions::from_mode(node.mode))?;
        }
        if !fs::symlink_metadata(root.join("SKILL.md"))?.is_file() {
            bail!("app snapshot needs a regular SKILL.md");
        }
        Ok(())
    }

    pub fn verify(&self, entry: &Provenance) -> Result<()> {
        let stage = tempfile::tempdir()?;
        self.materialize(stage.path())?;
        ensure!(
            content_digest(stage.path())? == entry.digest,
            "app snapshot digest mismatch"
        );
        Ok(())
    }

    pub fn install(&self, paths: &Paths, name: &str, entry: &CommandSkill) -> Result<()> {
        self.install_at(&crate::app::skill_dir(paths, name, entry), &entry.snapshot)
    }

    pub fn install_at(&self, dest: &Path, entry: &Provenance) -> Result<()> {
        self.verify(entry)?;
        if let Ok(meta) = fs::symlink_metadata(dest) {
            if !meta.is_dir() {
                bail!(
                    "cached app snapshot must be a directory: {}",
                    dest.display()
                );
            }
            ensure!(
                content_digest(dest)? == entry.digest,
                "cached snapshot digest mismatch"
            );
            return Ok(());
        }
        let parent = dest
            .parent()
            .context("snapshot destination has no parent")?;
        fs::create_dir_all(parent)?;
        let stage = tempfile::tempdir_in(parent)?;
        self.materialize(stage.path())?;
        fs::rename(stage.path(), dest)?;
        Ok(())
    }

    pub fn diff(&self, previous: Option<&Path>, reverse: bool, patch: bool) -> Result<String> {
        let stage = tempfile::tempdir()?;
        let before = stage.path().join("before");
        let after = stage.path().join("after");
        fs::create_dir(&before)?;
        fs::create_dir(&after)?;
        if let Some(previous) = previous {
            paths::copy_regular_tree(previous, &before)?;
        }
        self.materialize(&after)?;
        let mut command = Command::new("git");
        command
            .arg("diff")
            .arg(if patch { "--binary" } else { "--stat" });
        if reverse {
            command.arg("-R");
        }
        let output = command
            .args([
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--",
                "before",
                "after",
            ])
            .current_dir(stage.path())
            .output()?;
        if !matches!(output.status.code(), Some(0 | 1))
            || (output.status.code() == Some(1) && output.stdout.is_empty())
        {
            bail!(
                "reviewing app snapshot: git diff failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(String::from_utf8(output.stdout)?)
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn snapshots_validate_paths_modes_content_and_roots() {
        let entry = Provenance {
            version: "test".into(),
            digest: "0".repeat(64),
        };
        for (name, mode, message) in [
            ("../escape", 0o100644, "invalid app snapshot path"),
            ("/escape", 0o100644, "invalid app snapshot path"),
            ("SKILL.md", 0o104755, "special permissions"),
            ("SKILL.md", 0o100644, "digest mismatch"),
        ] {
            let snapshot = Snapshot {
                nodes: BTreeMap::from([(
                    name.into(),
                    Node {
                        mode,
                        bytes: Some(b"skill".to_vec()),
                    },
                )]),
            };
            assert!(format!("{:#}", snapshot.verify(&entry).unwrap_err()).contains(message));
        }
        let stage = tempfile::tempdir().unwrap();
        fs::create_dir(stage.path().join("real")).unwrap();
        std::os::unix::fs::symlink(stage.path().join("real"), stage.path().join("alias")).unwrap();
        assert!(Snapshot::capture(&stage.path().join("alias")).is_err());
    }
}
