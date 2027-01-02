//! Versioned, single-document output for read-only inspection commands.
use std::path::{Path, PathBuf, absolute};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::doctor::{self, Diagnostic};
use crate::info;
use crate::manifest;
use crate::paths::Paths;
use crate::plugins::InstallStatus;
use crate::profile::Active;
use crate::sync;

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
    let issue = Diagnostic::new(
        "runtime-error",
        None,
        None,
        format!("{error:#}"),
        if command == "search" {
            "Check the query, search endpoint and network connection, then retry."
        } else {
            "Correct the reported configuration or filesystem error and retry."
        },
    );
    if let Ok(issues) = diagnostics(&[issue]) {
        let _ = emit(command, "error", Value::Null, issues);
    }
}

fn path_value(path: &Path) -> Result<Value> {
    Ok(serde_json::to_value(absolute(path)?)?)
}

pub(crate) fn report_value(mut report: info::Report) -> Result<Value> {
    report.manifest = absolute(&report.manifest)?;
    report.content_path = report.content_path.as_deref().map(absolute).transpose()?;
    for link in &mut report.links {
        link.path = absolute(&link.path)?;
        let parent = link.path.parent().context("link path has no parent")?;
        for value in [&mut link.target, &mut link.recorded_target]
            .into_iter()
            .flatten()
        {
            *value = absolute(parent.join(&*value))?;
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
            *path = absolute(&*path)?;
        }
    }
    Ok(serde_json::to_value(report)?)
}

pub(crate) fn diagnostics(issues: &[Diagnostic]) -> Result<Value> {
    issues
        .iter()
        .map(|d| {
            Ok(json!({
                "code": d.code,
                "severity": "error",
                "skill": d.skill,
                "path": d.path.as_deref().map(path_value).transpose()?,
                "message": d.message,
                "remedy": d.remedy,
            }))
        })
        .collect::<Result<Vec<_>>>()
        .map(Value::Array)
}

pub fn health(command: &str, data: Value, issues: &[Diagnostic]) -> Result<bool> {
    let ok = issues.is_empty();
    emit(
        command,
        if ok { "ok" } else { "unhealthy" },
        data,
        diagnostics(issues)?,
    )?;
    Ok(ok)
}

pub fn doctor(paths: &Paths, active: &Active) -> Result<bool> {
    let issues = doctor::collect(paths, active)?;
    health(
        "doctor",
        json!({
            "active_profiles": active.names,
            "profile_source": active.from.to_string(),
        }),
        &issues,
    )
}

pub fn list(paths: &Paths, active: &Active) -> Result<bool> {
    let loaded = manifest::Loaded::open(paths)?;
    let records = sync::owned_links(paths)?;
    let mut issues: Vec<Diagnostic> =
        crate::repositories::pending(&loaded.manifest, &loaded.lock.repositories, active)
            .into_iter()
            .map(|alias| Diagnostic::missing_source(paths, &alias))
            .collect();
    let skills = list_skills(paths, active, &loaded, &records, &mut issues)?;
    let unmanaged = list_unmanaged(&loaded.manifest, &records)?;
    let plugins = list_plugins(paths, active, &loaded, &mut issues)?;
    health(
        "list",
        json!({
            "skills": skills,
            "plugins": plugins,
            "unmanaged": unmanaged,
            "active_profiles": active.names,
            "profile_source": active.from.to_string(),
        }),
        &issues,
    )
}

fn list_skills(
    paths: &Paths,
    active: &Active,
    loaded: &manifest::Loaded,
    records: &std::collections::BTreeMap<PathBuf, PathBuf>,
    issues: &mut Vec<Diagnostic>,
) -> Result<Vec<Value>> {
    let mut sorted: Vec<_> = loaded.manifest.skills.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut skills = Vec::with_capacity(sorted.len());
    for skill in sorted {
        if skill.enabled(active) {
            for (agent, link) in skill.missing_links() {
                issues.push(Diagnostic::new(
                    "not-linked",
                    Some(&skill.name),
                    Some(link),
                    format!("skill is not linked for {agent}"),
                    "Run skl sync to fix missing links.",
                ));
            }
        }
        skills.push(report_value(info::collect_loaded(
            paths,
            active,
            &skill.name,
            loaded,
            records,
        )?)?);
    }
    Ok(skills)
}

fn list_unmanaged(
    manifest: &manifest::Manifest,
    records: &std::collections::BTreeMap<PathBuf, PathBuf>,
) -> Result<Value> {
    let mut entries = info::collect_unmanaged(manifest, records);
    for entry in &mut entries {
        entry.path = absolute(&entry.path)?;
        if let Some(target) = &mut entry.target {
            let parent = entry
                .path
                .parent()
                .context("unmanaged path has no parent")?;
            *target = absolute(parent.join(&*target))?;
        }
    }
    entries.sort_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));
    Ok(serde_json::to_value(entries)?)
}

fn list_plugins(
    paths: &Paths,
    active: &Active,
    loaded: &manifest::Loaded,
    issues: &mut Vec<Diagnostic>,
) -> Result<Vec<Value>> {
    let state = crate::plugins::State::load(paths)?;
    let mut sorted: Vec<_> = loaded.manifest.plugins.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut plugins = Vec::with_capacity(sorted.len());
    for plugin in sorted {
        let report = crate::plugins::report(paths, active, plugin, &loaded.lock, &state)?;
        for agent in &report.agents {
            let (code, message) = match agent.status {
                InstallStatus::NotInstalled | InstallStatus::Outdated => (
                    "plugin-not-installed",
                    format!("plugin is not installed for {}", agent.agent),
                ),
                InstallStatus::Changed => (
                    "plugin-changed",
                    format!("{}'s copy changed since skl made it", agent.agent),
                ),
                InstallStatus::Installed
                | InstallStatus::Unavailable
                | InstallStatus::Disabled
                | InstallStatus::Stale => continue,
            };
            issues.push(Diagnostic::new(
                code,
                Some(&plugin.name),
                agent.install_path.clone(),
                message,
                "Run skl sync to install plugins.",
            ));
        }
        plugins.push(plugin_value(report)?);
    }
    Ok(plugins)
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
