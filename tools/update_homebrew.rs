use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

const TARGETS: [&str; 4] = [
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
];
const BASE: &str = "https://github.com/nanoxd/skl/releases/download/";

fn version(tag: &str) -> Result<[u64; 3]> {
    let parts = tag
        .strip_prefix('v')
        .context("release tag must start with v")?
        .split('.')
        .map(|part| {
            ensure!(
                !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()),
                "expected stable vMAJOR.MINOR.PATCH tag: {tag}"
            );
            Ok(part.parse::<u64>()?)
        })
        .collect::<Result<Vec<_>>>()?;
    parts
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid release tag: {tag}"))
}

/// Update only the four download/checksum pairs, preserving the rest of the formula.
/// Verify all archives before returning any changes. Older releases never downgrade it.
pub fn update(formula: &str, tag: &str, dist: &Path) -> Result<String> {
    // The stable tap must not follow prerelease or build-metadata tags.
    if tag.contains(['-', '+']) {
        return Ok(formula.to_owned());
    }
    let next = version(tag)?;
    let mut lines: Vec<String> = formula.lines().map(str::to_owned).collect();
    let mut replacements = Vec::new();
    let mut current = None;
    for target in TARGETS {
        let archive = format!("skl-{target}.tar.gz");
        let suffix = format!("/{archive}\"");
        let prefix = format!("url \"{BASE}");
        let matches: Vec<_> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.trim_start().starts_with(&prefix) && line.ends_with(&suffix))
            .collect();
        let &[(index, line)] = matches.as_slice() else {
            bail!("expected one formula URL for {target}");
        };
        let old_tag = line
            .trim()
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(&suffix))
            .with_context(|| format!("malformed formula URL for {target}"))?;
        let old = version(old_tag)?;
        if let Some(current) = current {
            ensure!(old == current, "formula has inconsistent release versions");
        }
        current = Some(old);
        let checksum_line = lines.get(index + 1).context("missing formula checksum")?;
        ensure!(
            checksum_line.trim().starts_with("sha256 \""),
            "missing checksum for {target}"
        );
        replacements.push((index, archive));
    }
    if current.is_some_and(|c| next < c) {
        return Ok(formula.to_owned());
    }
    for (index, archive) in replacements {
        let path = dist.join(&archive);
        let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let hash: String = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let sidecar = dist.join(format!("{archive}.sha256"));
        let checksum = std::fs::read_to_string(&sidecar)
            .with_context(|| format!("reading {}", sidecar.display()))?;
        let fields: Vec<_> = checksum.split_whitespace().collect();
        ensure!(
            fields == [hash.as_str(), archive.as_str()],
            "checksum mismatch for {archive}"
        );
        let [url, sha, ..] = lines.get_mut(index..).context("missing URL")? else {
            bail!("missing formula checksum");
        };
        let indent = url.strip_suffix(url.trim_start()).unwrap_or_default();
        *sha = format!("{indent}sha256 \"{hash}\"");
        *url = format!("{indent}url \"{BASE}{tag}/{archive}\"");
    }
    Ok(format!("{}\n", lines.join("\n")))
}

#[allow(dead_code, reason = "also included by CLI integration tests")]
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let [_, tag, dist] = args.as_slice() else {
        bail!("usage: update_homebrew <tag> <artifact-directory>");
    };
    let path = Path::new("Formula/skl.rb");
    let original = std::fs::read_to_string(path).context("reading Formula/skl.rb")?;
    let updated = update(&original, tag, Path::new(dist))?;
    if updated != original {
        // A disposable workflow checkout, never user configuration.
        std::fs::write(path, updated).context("writing Formula/skl.rb")?;
    }
    Ok(())
}
