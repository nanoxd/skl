//! Versioned, single-document output for read-only inspection commands.
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Value, json};

use crate::{
    doctor::{self, Diagnostic},
    export, info,
    lock::Lock,
    manifest,
    paths::Paths,
    profile::Active,
    sync,
};

pub(crate) fn emit(command: &str, status: &str, data: Value, diagnostics: Value) -> Result<()> {
    let text = serde_json::to_string(&json!({
        "schema_version": 2,
        "command": command,
        "status": status,
        "data": data,
        "diagnostics": diagnostics,
    }))?;
    println!("{text}");
    Ok(())
}

pub fn error(command: &str, error: &anyhow::Error) {
    if let Some(problems) = error.downcast_ref::<crate::lock_check::Problems>()
        && let Ok(issues) = diagnostics(&problems.diagnostics)
    {
        let _ = emit(command, "error", Value::Null, issues);
        return;
    }
    let issue = Diagnostic {
        code: "runtime-error",
        skill: None,
        path: None,
        message: format!("{error:#}"),
        remedy: if command == "search" {
            "Check the query, search endpoint and network connection, then retry."
        } else {
            "Correct the reported configuration or filesystem error and retry."
        },
    };
    if let Ok(issues) = diagnostics(&[issue]) {
        let _ = emit(command, "error", Value::Null, issues);
    }
}

fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(std::path::absolute(path)?)
}

fn path_value(path: &Path) -> Result<Value> {
    Ok(serde_json::to_value(absolute(path)?)?)
}

fn report_value(mut report: info::Report) -> Result<Value> {
    report.manifest = absolute(&report.manifest)?;
    report.content_path = report.content_path.as_deref().map(absolute).transpose()?;
    for link in &mut report.links {
        link.path = absolute(&link.path)?;
        for value in [&mut link.target, &mut link.recorded_target]
            .into_iter()
            .flatten()
        {
            *value = absolute(&link.path.parent().unwrap().join(&*value))?;
        }
    }
    Ok(serde_json::to_value(report)?)
}

pub(crate) fn plugin_value(mut report: crate::plugins::Report) -> Result<Value> {
    report.manifest = absolute(&report.manifest)?;
    for agent in &mut report.agents {
        for path in [
            &mut agent.content_path,
            &mut agent.recorded_target,
            &mut agent.install_path,
        ]
        .into_iter()
        .flatten()
        {
            *path = absolute(path)?;
        }
    }
    Ok(serde_json::to_value(report)?)
}

pub fn info(paths: &Paths, active: &Active, name: &str) -> Result<bool> {
    if let Some(report) = info::plugin(paths, active, name)? {
        emit("info", "ok", plugin_value(report)?, json!([]))?;
        return Ok(true);
    }
    let report = info::collect(paths, active, name)?;
    // Info reports observations; an unhealthy installation is still a successful inspection.
    emit("info", "ok", report_value(report)?, json!([]))?;
    Ok(true)
}

pub(crate) fn diagnostics(issues: &[Diagnostic]) -> Result<Value> {
    issues
        .iter()
        .map(|issue| {
            let Diagnostic {
                code,
                skill,
                path,
                message,
                remedy,
            } = issue;
            Ok(json!({
                "code": code, "severity": "error", "skill": skill,
                "path": path.as_deref().map(path_value).transpose()?,
                "message": message, "remedy": remedy,
            }))
        })
        .collect::<Result<Vec<_>>>()
        .map(Value::Array)
}

pub fn doctor(paths: &Paths, active: &Active) -> Result<bool> {
    let issues = doctor::collect(paths, active)?;
    let healthy = issues.is_empty();
    emit(
        "doctor",
        if healthy { "ok" } else { "unhealthy" },
        json!({
            "active_profiles": active.names,
            "profile_source": active.from.to_string(),
        }),
        diagnostics(&issues)?,
    )?;
    Ok(healthy)
}

pub fn list(paths: &Paths, active: &Active) -> Result<bool> {
    let mut manifest = manifest::load(paths)?;
    let lock = Lock::load(&paths.lock())?;
    let records = sync::owned_links(paths)?;
    crate::repositories::append(paths, &mut manifest, &lock.repositories)?;
    let explicit: BTreeSet<_> = manifest.skills.iter().map(|s| s.name.clone()).collect();
    export::append(paths, &mut manifest, &lock.commands, &Default::default())?;
    let mut issues = vec![];
    for alias in crate::repositories::pending(paths, &manifest, &lock.repositories, active)? {
        issues.push(Diagnostic {
            code: "source-not-locked",
            skill: None,
            path: Some(paths.lock()),
            message: format!("source `{alias}` wildcard coverage is missing or stale"),
            remedy: "Run skl sync to discover the source's skills.",
        });
    }
    let mut skills = vec![];
    let mut sorted: Vec<_> = manifest.skills.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    for skill in sorted {
        // Keep the same health/exit criteria as the human list command.
        if skill.enabled(active) {
            for agent in &skill.targets.agents {
                let link = agent.dir.join(&skill.name);
                if !(link.is_symlink() && link.join("SKILL.md").is_file()) {
                    issues.push(Diagnostic {
                        code: "not-linked",
                        skill: Some(skill.name.clone()),
                        path: Some(link),
                        message: format!("skill is not linked for {}", agent.id),
                        remedy: "Run skl sync to fix missing links.",
                    });
                }
            }
        }
        skills.push(report_value(info::collect_loaded(
            paths,
            active,
            &skill.name,
            &manifest,
            &lock,
            &records,
            explicit.contains(&skill.name),
        )?)?);
    }
    let mut seen = BTreeSet::new();
    let mut unmanaged = vec![];
    for agent in manifest
        .agents
        .iter()
        .chain(manifest.skills.iter().flat_map(|s| &s.targets.agents))
    {
        if !seen.insert(agent.dir.clone()) {
            continue;
        }
        // Match human list's best-effort directory discovery.
        let Ok(entries) = fs::read_dir(&agent.dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            let name = crate::file_name(&path);
            if name.starts_with('.') {
                continue;
            }
            let target = fs::read_link(&path).ok();
            if target.is_some() && records.get(&path) == target.as_ref() {
                continue;
            }
            let kind = if target.is_some() {
                "symlink"
            } else if path.is_dir() {
                "directory"
            } else {
                "file"
            };
            let target = target
                .map(|t| path_value(&path.parent().unwrap().join(t)))
                .transpose()?;
            unmanaged.push(json!({
                "agent": agent.id, "name": name, "path": path_value(&path)?,
                "kind": kind, "target": target,
            }));
        }
    }
    unmanaged.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    let state = crate::plugins::State::load(paths)?;
    let mut plugins = vec![];
    let mut sorted: Vec<_> = manifest.plugins.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    for plugin in sorted {
        let report = crate::plugins::report(paths, active, plugin, &lock, &state)?;
        // Keep the same health criteria as the human list command.
        for agent in &report.agents {
            let (code, message) = match agent.status {
                crate::plugins::InstallStatus::NotInstalled
                | crate::plugins::InstallStatus::Outdated => (
                    "plugin-not-installed",
                    format!("plugin is not installed for {}", agent.agent),
                ),
                crate::plugins::InstallStatus::Changed => (
                    "plugin-changed",
                    format!("{}'s copy changed since skl made it", agent.agent),
                ),
                _ => continue,
            };
            issues.push(Diagnostic {
                code,
                skill: Some(plugin.name.clone()),
                path: agent.install_path.clone(),
                message,
                remedy: "Run skl sync to install plugins.",
            });
        }
        plugins.push(plugin_value(report)?);
    }
    let healthy = issues.is_empty();
    emit(
        "list",
        if healthy { "ok" } else { "unhealthy" },
        json!({
            "skills": skills, "plugins": plugins, "unmanaged": unmanaged,
            "active_profiles": active.names, "profile_source": active.from.to_string(),
        }),
        diagnostics(&issues)?,
    )?;
    Ok(healthy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn non_utf8_paths_fail_serialization_without_panicking() {
        let path = PathBuf::from(std::ffi::OsString::from_vec(b"/invalid-\xff".to_vec()));
        assert!(path_value(&path).is_err());
    }
}
