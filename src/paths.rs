use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

/// Every location skl reads or writes, resolved once from the environment.
#[derive(Clone)]
pub struct Paths {
    pub home: PathBuf,
    /// Explicit project root; absent for machine-wide installs.
    pub project: Option<PathBuf>,
    /// HOME with symlinks resolved, so paths from the working directory still shorten.
    home_real: Option<PathBuf>,
    pub config: PathBuf,
    pub data: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Self> {
        let home = env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .context("HOME is not set")?;
        let config = dir_from_env("SKL_CONFIG_DIR", "XDG_CONFIG_HOME")
            .unwrap_or_else(|| home.join(".config/skl"));
        let data = dir_from_env("SKL_DATA_DIR", "XDG_DATA_HOME")
            .unwrap_or_else(|| home.join(".local/share/skl"));
        let home_real = home.canonicalize().ok().filter(|real| *real != home);
        Ok(Self {
            home,
            project: None,
            home_real,
            config,
            data,
        })
    }

    /// Project configuration is portable; machine-local caches and ownership are
    /// keyed by canonical root so separate checkouts never share ownership state.
    pub fn for_project(root: &Path) -> Result<Self> {
        let mut paths = Self::from_env()?;
        let root = root
            .canonicalize()
            .with_context(|| format!("cannot open project {}", root.display()))?;
        ensure!(
            root.is_dir(),
            "project {} is not a directory",
            root.display()
        );
        let key = hex_sha256(root.as_os_str().as_encoded_bytes());
        paths.config = root.clone();
        paths.data = paths.data.join("projects").join(key);
        paths.project = Some(root);
        Ok(paths)
    }

    /// Keep local sources beneath the manifest directory portable across checkouts.
    pub fn manifest_path(&self, path: &Path) -> String {
        let config_real = self.config.canonicalize().ok();
        let relative = path.strip_prefix(&self.config).ok().or_else(|| {
            config_real
                .as_ref()
                .and_then(|config| path.strip_prefix(config).ok())
        });
        match relative {
            Some(relative) if relative.as_os_str().is_empty() => ".".into(),
            Some(relative) => relative.display().to_string(),
            None => self.tilde(path),
        }
    }

    pub fn manifest(&self) -> PathBuf {
        self.config.join("skills.toml")
    }

    pub fn lock(&self) -> PathBuf {
        self.config.join("skills.lock")
    }

    pub fn repos(&self) -> PathBuf {
        self.data.join("repos")
    }

    pub fn store(&self) -> PathBuf {
        self.data.join("store")
    }

    pub fn store_dir(&self, url: &str, commit: &str, subdir: &str) -> PathBuf {
        self.store()
            .join(crate::git::cache_key(url))
            .join(commit)
            .join(crate::sync::store_name(subdir))
    }

    /// Extracts `(repo_or_bucket, commit_or_digest)` from a path inside `<data>/store`.
    pub fn store_live_key(&self, target: &Path) -> Option<(String, String)> {
        let rest = target.strip_prefix(self.store()).ok()?;
        let mut parts = rest
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned());
        Some((parts.next()?, parts.next()?))
    }

    pub fn state(&self) -> PathBuf {
        self.data.join("state.toml")
    }

    /// This machine's active profiles. Lives in the data directory so dotfiles never
    /// carry it to another machine.
    pub fn profile(&self) -> PathBuf {
        self.data.join("profile")
    }

    pub fn backups(&self) -> PathBuf {
        self.data.join("backup")
    }

    /// Expands `~`, and resolves relative paths against the manifest's directory so a
    /// dotfiles repo can keep local skills next to its manifest.
    pub fn expand(&self, path: &str) -> PathBuf {
        if path == "~" {
            self.home.clone()
        } else if let Some(rest) = path.strip_prefix("~/") {
            self.home.join(rest)
        } else {
            self.config.join(path)
        }
    }

    /// Shortens paths under HOME to `~/...` for output and for portable manifest entries.
    pub fn tilde(&self, path: &Path) -> String {
        let rest = path.strip_prefix(&self.home).or_else(|err| {
            self.home_real
                .as_ref()
                .map_or(Err(err), |real| path.strip_prefix(real))
        });
        match rest {
            Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        }
    }
}

fn dir_from_env(own: &str, xdg: &str) -> Option<PathBuf> {
    let non_empty = |key| {
        env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    non_empty(own).or_else(|| {
        // XDG base directories must be absolute; invalid values use the default.
        non_empty(xdg)
            .filter(|path| path.is_absolute())
            .map(|dir| dir.join("skl"))
    })
}

pub fn hex_bytes(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    let bytes = bytes.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn hex_sha256(data: &[u8]) -> String {
    hex_bytes(Sha256::digest(data))
}

pub fn read_optional(path: &Path) -> std::io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Canonicalize the nearest existing ancestor even when `path` does not exist yet.
pub fn resolve_ancestors(path: &Path) -> Result<PathBuf> {
    if let Ok(real) = path.canonicalize() {
        return Ok(real);
    }
    let path = std::path::absolute(path)?;
    let parent = path.parent().context("path has no existing ancestor")?;
    let name = path.file_name().context("path has no filename")?;
    Ok(resolve_ancestors(parent)?.join(name))
}

pub fn sorted_children(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn display_dir(dir: &str) -> &str {
    if dir.is_empty() { "." } else { dir }
}

pub fn join_rel(dir: &str, file: &str) -> String {
    if dir.is_empty() {
        file.to_owned()
    } else {
        format!("{dir}/{file}")
    }
}

pub fn tree_spec(commit: &str, dir: &str) -> String {
    if dir.is_empty() {
        commit.to_owned()
    } else {
        format!("{commit}:{dir}")
    }
}

pub fn short_sha(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

pub fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn is_valid_subdir(dir: &str) -> bool {
    dir.is_empty() || dir.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Escape control characters so untrusted metadata cannot inject terminal sequences.
pub fn escape_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Copies a tree containing only regular files and directories, preserving directory modes.
pub fn copy_regular_tree(source: &Path, dest: &Path) -> Result<()> {
    for path in sorted_children(source)? {
        let name = path.file_name().context("entry has no filename")?;
        let target = dest.join(name);
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            fs::create_dir(&target)?;
            copy_regular_tree(&path, &target)?;
            fs::set_permissions(&target, meta.permissions())?;
        } else if meta.is_file() {
            fs::copy(&path, &target)?;
        } else {
            bail!("unsupported file: {}", path.display());
        }
    }
    Ok(())
}
