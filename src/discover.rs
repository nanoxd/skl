use anyhow::Result;

use crate::git::Git;
use crate::manifest;
use crate::paths::{display_dir, escape_controls};

/// Inspect a remote using disposable storage, independent of installed state.
pub fn run(source: &str, git_ref: Option<&str>) -> Result<bool> {
    let source = crate::source::Source::parse(source, git_ref, None)?;
    let url = manifest::source_url(&source.repository)?;
    let temporary = tempfile::tempdir()?;
    let git = Git::new(temporary.path().join("repos"));
    let commit = source.resolve(&git, &url)?;
    let repo = git.ensure_commit(&url, &commit)?;
    // A tree URL can name one skill or a collection folder holding several.
    let (mut candidates, _) = git.lookup(&repo, &commit, source.subdir.as_deref())?;
    if let Some(skill) = &source.skill {
        candidates.retain(|c| &c.name == skill || &c.dir_name == skill);
    }
    candidates.sort_by(|a, b| a.subdir.cmp(&b.subdir));
    println!("Source: {}", escape_controls(&url));
    println!("Commit: {commit}");
    let dirs: Vec<&str> = candidates.iter().map(|c| c.subdir.as_str()).collect();
    let files = git.files(&repo, &commit)?;
    for plugin in crate::plugin::containing(&git, &repo, &commit, &files, &dirs) {
        let extras = if plugin.has_more() {
            format!(", also ships {} that skl doesn't install", plugin.extras())
        } else {
            String::new()
        };
        println!(
            "Plugin: {} ({}){}",
            escape_controls(&plugin.name),
            escape_controls(display_dir(&plugin.root)),
            escape_controls(&extras)
        );
    }
    if candidates.is_empty() {
        println!("No skills found (no regular-file SKILL.md).");
    } else {
        println!("\nNAME\tSUBDIRECTORY\tDESCRIPTION");
        for candidate in candidates {
            println!(
                "{}\t{}\t{}",
                escape_controls(&candidate.name),
                escape_controls(display_dir(&candidate.subdir)),
                escape_controls(candidate.description.as_deref().unwrap_or(""))
            );
        }
    }
    Ok(true)
}
