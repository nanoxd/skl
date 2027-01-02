//! Validate pins before using them, and check manifest coverage without a store.
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::json;

use crate::doctor::Diagnostic;
use crate::json;
use crate::lock::Lock;
use crate::manifest::{self, Origin};
use crate::paths::{Paths, is_hex};
use crate::profile::Active;
use crate::repositories;

#[derive(Debug)]
pub struct Problems {
    path: PathBuf,
    pub diagnostics: Vec<Diagnostic>,
}

impl fmt::Display for Problems {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "invalid lockfile {}", self.path.display())?;
        for issue in &self.diagnostics {
            writeln!(f, "  {}", issue.message)?;
        }
        if let Some(first) = self.diagnostics.first() {
            write!(f, "{}", first.remedy)?;
        }
        Ok(())
    }
}

impl std::error::Error for Problems {}

impl Problems {
    pub fn new(path: &Path) -> Self {
        Self {
            path: std::path::absolute(path).unwrap_or_else(|_| path.into()),
            diagnostics: vec![],
        }
    }

    fn push(
        &mut self,
        code: &'static str,
        name: Option<&str>,
        message: String,
        remedy: &'static str,
    ) {
        self.diagnostics.push(Diagnostic::new(
            code,
            name,
            Some(self.path.clone()),
            message,
            remedy,
        ));
    }

    fn hex(&mut self, code: &'static str, name: &str, field: String, value: &str, length: usize) {
        if is_hex(value, length) {
            return;
        }
        let actual = if value.bytes().all(|b| b.is_ascii_hexdigit()) {
            format!("found {}", value.len())
        } else {
            format!(
                "found {} characters including non-hexadecimal input",
                value.chars().count()
            )
        };
        self.push(
            code,
            Some(name),
            format!("{field} expected {length} hexadecimal characters, {actual}"),
            "Restore a known-good skills.lock from version control before syncing. Do not guess missing digits.",
        );
    }

    pub fn commit(&mut self, table: &str, name: &str, value: &str) {
        self.hex(
            "invalid-commit",
            name,
            format!("{table}.{name}.commit"),
            value,
            40,
        );
    }

    pub fn digest(&mut self, name: &str, field: String, value: &str) {
        self.hex("invalid-digest", name, field, value, 64);
    }

    pub fn finish(self) -> Result<()> {
        if self.diagnostics.is_empty() {
            Ok(())
        } else {
            Err(self.into())
        }
    }

    fn drift(&mut self, name: Option<&str>, message: String) {
        self.push(
            "lock-drift",
            name,
            message,
            "Run skl sync on a machine with the required sources and review the lockfile changes.",
        );
    }
}

/// Expand both kinds of source here so offline checks and locked installs
/// reject the same collisions and stale pins before consulting the cache.
pub fn validate(
    paths: &Paths,
    active: &Active,
    manifest: &mut manifest::Manifest,
    lock: &Lock,
) -> Result<Problems> {
    repositories::append(paths, manifest, &lock.repositories)?;
    let mut out = Problems::new(&paths.lock());
    if lock.version != lock.version_for_plugins() {
        out.drift(
            None,
            "lock version 4 requires plugin pins and plugin pins require version 4".into(),
        );
    }
    check_sources(active, manifest, lock, &mut out);
    check_skills_and_commands(active, manifest, lock, &mut out);
    check_plugins(active, manifest, lock, &mut out);
    crate::export::append(paths, manifest, &lock.commands, &Default::default())?;
    Ok(out)
}

fn check_sources(active: &Active, manifest: &manifest::Manifest, lock: &Lock, out: &mut Problems) {
    for alias in repositories::pending(manifest, &lock.repositories, active) {
        out.drift(
            None,
            format!("source `{alias}` wildcard coverage is out of date or missing"),
        );
    }
    for alias in lock.repositories.keys() {
        if !manifest.repositories.contains_key(alias)
            && !manifest
                .apps
                .get(alias)
                .is_some_and(|app| !app.enabled(active) || app.skills.is_none())
        {
            out.drift(
                None,
                format!("removed wildcard source `{alias}` still has coverage"),
            );
        }
    }
    for (alias, app) in manifest.apps.iter().filter(|(_, app)| app.enabled(active)) {
        for name in app.locked_names(alias, lock) {
            if !lock
                .commands
                .get(&name)
                .is_some_and(|e| e.repository.as_ref() == Some(alias) && e.producer == app.producer)
            {
                out.drift(
                    Some(&name),
                    format!("missing or stale snapshot for `{alias}.{name}`"),
                );
            }
        }
    }
}

fn check_skills_and_commands(
    active: &Active,
    manifest: &manifest::Manifest,
    lock: &Lock,
    out: &mut Problems,
) {
    for skill in manifest.skills.iter().filter(|s| s.enabled(active)) {
        let name = &skill.name;
        let matches = match &skill.origin {
            Origin::Git(origin) => lock.skills.get(name).is_some_and(|e| e.matches(origin)),
            Origin::Command(origin) => lock
                .commands
                .get(name)
                .is_some_and(|e| e.repository.is_none() && e.producer == *origin),
            Origin::App(_) | Origin::Local(_) | Origin::OptionalLocal(_) => continue,
        };
        if !matches {
            out.drift(
                Some(name),
                format!("skills.lock is out of date for {name} (missing or stale pin)"),
            );
        }
    }
    for name in lock.skills.keys() {
        if !manifest.keeps_git_pin(name, active) {
            out.drift(Some(name), format!("unused Git pin for `{name}`"));
        }
    }
    for (name, entry) in &lock.commands {
        let selected = match &entry.repository {
            Some(alias) => manifest
                .apps
                .get(alias)
                .is_some_and(|app| !app.enabled(active) || app.selects(name)),
            None => manifest
                .skills
                .iter()
                .any(|s| s.name == *name && matches!(s.origin, Origin::Command(_))),
        };
        if !selected {
            out.drift(Some(name), format!("unused snapshot for `{name}`"));
        }
    }
}

fn check_plugins(active: &Active, manifest: &manifest::Manifest, lock: &Lock, out: &mut Problems) {
    for plugin in manifest.plugins.iter().filter(|p| p.enabled(active)) {
        if !lock
            .plugins
            .get(&plugin.name)
            .is_some_and(|entry| entry.matches(plugin))
        {
            out.drift(
                Some(&plugin.name),
                format!("missing or stale plugin pin for `{}`", plugin.name),
            );
        }
    }
    for name in lock.plugins.keys() {
        if !manifest.plugins.iter().any(|p| p.name == *name) {
            out.drift(Some(name), format!("unused plugin pin for `{name}`"));
        }
    }
}

pub fn run(paths: &Paths, active: &Active, as_json: bool) -> Result<bool> {
    let mut manifest = manifest::load(paths)?;
    let lock = Lock::load(&paths.lock())?;
    let out = validate(paths, active, &mut manifest, &lock)?;
    let ok = out.diagnostics.is_empty();
    if as_json {
        return json::health(
            "lock check",
            json!({"active_profiles": active.names, "os": std::env::consts::OS}),
            &out.diagnostics,
        );
    }
    if ok {
        println!("Lockfile covers the active manifest.");
    } else {
        eprintln!("{out}");
    }
    Ok(ok)
}
