use anyhow::{Context, Result, bail};

/// Promote only the tagged snapshot's unreleased notes. Existing releases are
/// unchanged, so reruns and manually prepared release headings are supported.
pub fn prepare(changelog: &str, tag: &str, date: &str) -> Result<(String, String)> {
    let version = tag
        .strip_prefix('v')
        .context("release tag must start with v")?;
    if version.is_empty()
        || !version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-+".contains(&c))
    {
        bail!("invalid release tag: {tag}");
    }
    let heading = format!("## [{version}]");
    let section = |name: &str| {
        let mut offset = 0;
        for line in changelog.split_inclusive('\n') {
            let start = offset;
            offset += line.len();
            let text = line.trim_end();
            if text == name || text.starts_with(&format!("{name} - ")) {
                let mut end = offset;
                for next in changelog.get(offset..)?.split_inclusive('\n') {
                    if next.starts_with("## ") {
                        break;
                    }
                    end += next.len();
                }
                return Some((start, offset, end));
            }
        }
        None
    };
    let existing = section(&heading);
    let (start, body, end) = existing
        .or_else(|| section("## [Unreleased]"))
        .context("CHANGELOG.md has neither a release entry nor [Unreleased]")?;
    let notes = changelog
        .get(body..end)
        .context("invalid changelog slice")?
        .trim();
    if !notes
        .lines()
        .any(|line| !line.trim().is_empty() && !line.starts_with('#'))
    {
        bail!("Missing or empty changelog entry for {version}");
    }
    let updated = if existing.is_some() {
        changelog.to_owned()
    } else {
        let prefix = changelog.get(..start).context("invalid changelog prefix")?;
        let rest = changelog.get(body..).context("invalid changelog body")?;
        format!("{prefix}## [Unreleased]\n\n{heading} - {date}\n{rest}")
    };
    Ok((updated, format!("{notes}\n")))
}

/// The binaries report the package version, so a tag that names another version
/// would publish binaries and a Homebrew formula that disagree.
pub fn check_version(tag: &str, package: &str) -> Result<()> {
    if tag.strip_prefix('v') != Some(package) {
        bail!(
            "release tag {tag} doesn't match version {package} in Cargo.toml. Bump the version before tagging."
        );
    }
    Ok(())
}

#[allow(dead_code, reason = "also included by CLI integration tests")]
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let [_, tag, date] = args.as_slice() else {
        bail!("usage: prepare_release <tag> <YYYY-MM-DD>");
    };
    check_version(tag, env!("CARGO_PKG_VERSION"))?;
    let original = std::fs::read_to_string("CHANGELOG.md").context("reading CHANGELOG.md")?;
    let (updated, notes) = prepare(&original, tag, date)?;
    // These are disposable workflow checkout files; never write user config.
    std::fs::write("release-notes.md", notes).context("writing release-notes.md")?;
    if updated != original {
        std::fs::write("CHANGELOG.md", updated).context("writing CHANGELOG.md")?;
    }
    Ok(())
}
