use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};

/// Shells out to git so private repos use the same SSH keys and credential helpers
/// as everything else on the machine.
pub struct Git {
    repos: PathBuf,
    fetch_locks: Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>,
}

/// A directory in a repo that holds a SKILL.md.
#[derive(Clone)]
pub struct Candidate {
    pub subdir: String,
    /// The `name` from SKILL.md's frontmatter, falling back to the directory name.
    pub name: String,
    pub dir_name: String,
    pub description: Option<String>,
}

/// The skills a manifest entry without `subdir` resolves to. Frontmatter names win
/// over directory names, and a repo with a single skill matches any name.
pub fn matching<'a>(candidates: &'a [Candidate], name: &str) -> Vec<&'a Candidate> {
    let by_name: Vec<_> = candidates.iter().filter(|c| c.name == name).collect();
    if !by_name.is_empty() {
        return by_name;
    }
    let by_dir: Vec<_> = candidates.iter().filter(|c| c.dir_name == name).collect();
    if !by_dir.is_empty() || candidates.len() != 1 {
        return by_dir;
    }
    candidates.iter().collect()
}

/// Whether repository directory `dir` is `scope` or inside it. No scope is the
/// whole repository.
pub fn within(dir: &str, scope: Option<&str>) -> bool {
    match scope {
        None => true,
        Some(scope) => {
            dir == scope
                || dir
                    .strip_prefix(scope)
                    .is_some_and(|rest| rest.starts_with('/'))
        }
    }
}

/// The directories holding duplicate names, as a hint toward the `subdir` that
/// keeps one copy: each skill's parent directory.
pub fn parents(dirs: &[&str]) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    dirs.iter()
        .map(|dir| {
            dir.rsplit_once('/')
                .map_or(".", |(parent, _)| parent)
                .to_owned()
        })
        .filter(|parent| seen.insert(parent.clone()))
        .collect()
}

impl Git {
    pub fn new(repos: PathBuf) -> Self {
        Self {
            repos,
            fetch_locks: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn repo_dir(&self, url: &str) -> PathBuf {
        self.repos.join(format!("{}.git", cache_key(url)))
    }

    /// Resolves a branch, tag or HEAD on the remote to a commit. Full SHAs are returned
    /// as is, since a remote can't be asked for them by name.
    pub fn resolve(&self, url: &str, git_ref: Option<&str>) -> Result<String> {
        if let Some(sha) = git_ref.filter(|r| is_full_sha(r)) {
            return Ok(sha.to_ascii_lowercase());
        }
        let pattern = git_ref.unwrap_or("HEAD");
        let out = run(git().args(["ls-remote", url, pattern]))
            .with_context(|| format!("looking up {pattern} in {url}"))?;
        let refs: Vec<(&str, &str)> = out
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .collect();
        let exact = |name: String| refs.iter().find(|(_, r)| *r == name).map(|(sha, _)| *sha);
        let found = match git_ref {
            None => exact("HEAD".into()),
            Some(r) => exact(format!("refs/tags/{r}^{{}}"))
                .or_else(|| exact(format!("refs/tags/{r}")))
                .or_else(|| exact(format!("refs/heads/{r}")))
                .or_else(|| exact(r.into())),
        };
        match found {
            Some(sha) => Ok(sha.into()),
            None if git_ref
                .is_some_and(|r| r.len() >= 7 && r.chars().all(|c| c.is_ascii_hexdigit())) =>
            {
                bail!("`{pattern}` looks like a short commit SHA: use the full 40 characters")
            }
            None => bail!("{url} has no branch or tag named `{pattern}`"),
        }
    }

    /// The branch the remote's HEAD points at, if it advertises one.
    pub fn default_branch(&self, url: &str) -> Result<Option<String>> {
        let out = run(git().args(["ls-remote", "--symref", url, "HEAD"]))
            .with_context(|| format!("looking up the default branch of {url}"))?;
        Ok(out.lines().find_map(|line| {
            let (target, name) = line.strip_prefix("ref: ")?.split_once('\t')?;
            let branch = target.strip_prefix("refs/heads/")?;
            (name == "HEAD").then(|| branch.to_owned())
        }))
    }

    /// A tree URL cannot distinguish slash-containing refs from directories.
    pub fn check_tree_ref(&self, url: &str, tail: &str) -> Result<()> {
        let refs = run(git().args(["ls-remote", "--heads", "--tags", url]))?;
        for line in refs.lines() {
            let Some((_, name)) = line.split_once('\t') else {
                continue;
            };
            let Some(name) = name
                .strip_prefix("refs/heads/")
                .or_else(|| name.strip_prefix("refs/tags/"))
            else {
                continue;
            };
            if name.contains('/')
                && (tail == name
                    || tail
                        .strip_prefix(name)
                        .is_some_and(|rest| rest.starts_with('/')))
            {
                bail!(
                    "tree URL may refer to `{name}`; specify --ref explicitly to separate the ref from the skill directory"
                );
            }
        }
        Ok(())
    }

    fn fetch_lock(&self, repo: &Path) -> Arc<Mutex<()>> {
        self.fetch_locks
            .lock()
            .unwrap()
            .entry(repo.to_owned())
            .or_default()
            .clone()
    }

    // Aliases and different commits can share a bare cache. Use the same
    // path to select the lock and to initialize or fetch into the cache.
    fn with_cache<T>(&self, url: &str, update: impl FnOnce(PathBuf) -> T) -> T {
        let repo = self.repo_dir(url);
        let lock = self.fetch_lock(&repo);
        let _guard = lock.lock().unwrap();
        update(repo)
    }

    /// Makes sure the commit is in the local cache, fetching only that commit when the
    /// remote allows it.
    pub fn ensure_commit(&self, url: &str, commit: &str) -> Result<PathBuf> {
        self.with_cache(url, |repo| {
            if !repo.join("HEAD").exists() {
                fs::create_dir_all(&self.repos)?;
                run(git().args(["init", "--bare", "-q"]).arg(&repo))?;
            }
            if has_commit(&repo, commit) {
                return Ok(repo);
            }
            let shallow = run(git().arg("-C").arg(&repo).args([
                "fetch",
                "-q",
                "--no-tags",
                "--depth",
                "1",
                url,
                commit,
            ]));
            if shallow.is_err() || !has_commit(&repo, commit) {
                let mut full = git();
                full.arg("-C").arg(&repo).args(["fetch", "-q", "--no-tags"]);
                if run(git()
                    .arg("-C")
                    .arg(&repo)
                    .args(["rev-parse", "--is-shallow-repository"]))?
                .trim()
                    == "true"
                {
                    full.arg("--unshallow");
                }
                full.args([
                    url,
                    "+refs/heads/*:refs/heads/*",
                    "+refs/tags/*:refs/tags/*",
                ]);
                run(&mut full).with_context(|| format!("fetching {url}"))?;
            }
            if !has_commit(&repo, commit) {
                bail!("{url} has no commit {commit}");
            }
            Ok(repo)
        })
    }

    pub fn candidates(&self, repo: &Path, commit: &str) -> Result<Vec<Candidate>> {
        self.collect(repo, commit, |_| true)
    }

    /// The skill in exactly `selected`, or every skill when unset.
    pub fn candidates_in(
        &self,
        repo: &Path,
        commit: &str,
        selected: Option<&str>,
    ) -> Result<Vec<Candidate>> {
        let Some(directory) = selected else {
            return self.candidates(repo, commit);
        };
        let directory = if directory == "." { "" } else { directory };
        self.collect(repo, commit, |subdir| subdir == directory)
    }

    /// Every skill at or beneath `scope`, or in the whole repository when unset.
    pub fn candidates_under(
        &self,
        repo: &Path,
        commit: &str,
        scope: Option<&str>,
    ) -> Result<Vec<Candidate>> {
        self.collect(repo, commit, |subdir| within(subdir, scope))
    }

    /// The skill in `directory`, or the collection of skills beneath it when it has
    /// no SKILL.md of its own. The flag reports a collection.
    pub fn lookup(
        &self,
        repo: &Path,
        commit: &str,
        directory: Option<&str>,
    ) -> Result<(Vec<Candidate>, bool)> {
        let exact = self.candidates_in(repo, commit, directory)?;
        match directory {
            Some(dir) if exact.is_empty() && dir != "." => {
                Ok((self.candidates_under(repo, commit, Some(dir))?, true))
            }
            _ => Ok((exact, false)),
        }
    }

    /// Regular files in a commit, as repository paths.
    pub fn files(&self, repo: &Path, commit: &str) -> Result<Vec<String>> {
        let files = run(git()
            .arg("-C")
            .arg(repo)
            .args(["ls-tree", "-r", "-z", commit]))?;
        // `<mode> <type> <sha>\t<path>`. Only regular files count, so a symlinked
        // SKILL.md that might point anywhere is never taken for a skill.
        Ok(files
            .split('\0')
            .filter_map(|entry| entry.split_once('\t'))
            .filter(|(meta, _)| meta.starts_with("100"))
            .map(|(_, file)| file.to_owned())
            .collect())
    }

    /// The contents of one file in a commit.
    pub fn read(&self, repo: &Path, commit: &str, file: &str) -> Result<String> {
        run(git()
            .arg("-C")
            .arg(repo)
            .args(["cat-file", "-p", &format!("{commit}:{file}")]))
    }

    fn collect(
        &self,
        repo: &Path,
        commit: &str,
        keep: impl Fn(&str) -> bool,
    ) -> Result<Vec<Candidate>> {
        let mut found = Vec::new();
        for file in self.files(repo, commit)? {
            let subdir = if file == "SKILL.md" {
                ""
            } else if let Some(dir) = file.strip_suffix("/SKILL.md") {
                dir
            } else {
                continue;
            };
            if !keep(subdir) {
                continue;
            }
            let text = self.read(repo, commit, &file)?;
            let dir_name = match subdir.rsplit('/').next() {
                Some(name) if !name.is_empty() => name.to_string(),
                _ => repo_name(repo),
            };
            let name = frontmatter_name(&text).unwrap_or_else(|| dir_name.clone());
            found.push(Candidate {
                subdir: subdir.into(),
                name,
                dir_name,
                description: frontmatter_description(&text),
            });
        }
        prefer_visible_skills(&mut found);
        Ok(found)
    }

    /// Compares two trees, such as `<commit>:<dir>`, as a diffstat, plus the full
    /// diff when `patch` is set. Empty when nothing changed.
    pub fn diff(&self, repo: &Path, old: &str, new: &str, patch: bool) -> Result<String> {
        let mut cmd = git();
        cmd.arg("-C").arg(repo).args([
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--stat=100",
            "--summary",
        ]);
        if patch {
            cmd.args(["--patch", "--binary", "--no-textconv"]);
        }
        run(cmd.args([old, new]))
    }

    /// Export a baseline using only an existing repository. Never initialize or fetch,
    /// including Git's implicit lazy fetching from partial clones.
    pub fn export_cached(&self, url: &str, commit: &str, subdir: &str, dest: &Path) -> Result<()> {
        if !is_full_sha(commit) {
            bail!("baseline requires a full locked commit SHA");
        }
        let repo = self.repo_dir(url);
        if !repo.join("HEAD").is_file() {
            bail!("cached repository is unavailable: {}", repo.display());
        }
        self.export_inner(&repo, commit, subdir, dest, true)
    }

    /// Writes one directory of `commit` into `dest`. The caller extracts to a temporary
    /// directory and renames it into place.
    pub fn export(&self, repo: &Path, commit: &str, subdir: &str, dest: &Path) -> Result<()> {
        self.export_inner(repo, commit, subdir, dest, false)
    }

    fn export_inner(
        &self,
        repo: &Path,
        commit: &str,
        subdir: &str,
        dest: &Path,
        offline: bool,
    ) -> Result<()> {
        let tree = if subdir.is_empty() {
            commit.to_string()
        } else {
            format!("{commit}:{subdir}")
        };
        fs::create_dir_all(dest)?;
        let mut command = git();
        if offline {
            command
                .env("GIT_NO_LAZY_FETCH", "1")
                .env("GIT_ALLOW_PROTOCOL", "")
                .env("GIT_OPTIONAL_LOCKS", "0")
                .args(["-c", "protocol.allow=never"]);
        }
        let mut archive = command
            .arg("-C")
            .arg(repo)
            .args(["archive", "--format=tar", &tree])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("running git archive")?;
        let tar = Command::new("tar")
            .arg("-xf")
            .arg("-")
            .arg("-C")
            .arg(dest)
            .stdin(archive.stdout.take().expect("piped stdout"))
            .output()
            .context("running tar")?;
        let archived = archive.wait_with_output()?;
        if !archived.status.success() {
            bail!(
                "git archive {commit} failed: {}",
                String::from_utf8_lossy(&archived.stderr).trim()
            );
        }
        if !tar.status.success() {
            bail!(
                "extracting {commit} failed: {}",
                String::from_utf8_lossy(&tar.stderr).trim()
            );
        }
        Ok(())
    }
}

pub fn frontmatter_name(text: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    for line in lines {
        let line = line.trim_end();
        if line == "---" {
            break;
        }
        if let Some(value) = line.strip_prefix("name:") {
            let value = value.trim().trim_matches(|c| c == '"' || c == '\'').trim();
            return (!value.is_empty()).then(|| value.to_string());
        }
    }
    None
}

/// A filesystem-safe name for a repo, shared by the git cache and the store.
pub fn cache_key(url: &str) -> String {
    let trimmed = url
        .split_once("://")
        .map_or(url, |(_, rest)| rest)
        .trim_start_matches("git@")
        .trim_end_matches('/')
        .trim_end_matches(".git");
    let key: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    key.trim_matches('_').to_string()
}

fn repo_name(repo: &Path) -> String {
    let file = repo
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let key = file.trim_end_matches(".git");
    key.rsplit('_').next().unwrap_or(key).to_string()
}

/// Named refs can move. A full commit ref already identifies the only valid pin.
pub fn pin_matches(requested: Option<&str>, recorded: Option<&str>, commit: &str) -> bool {
    match requested {
        Some(sha) if is_full_sha(sha) => {
            recorded.is_some_and(|r| sha.eq_ignore_ascii_case(r))
                && sha.eq_ignore_ascii_case(commit)
        }
        _ => requested == recorded,
    }
}

fn is_full_sha(value: &str) -> bool {
    value.len() == 40 && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn has_commit(repo: &Path, commit: &str) -> bool {
    git()
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "-e", &format!("{commit}^{{commit}}")])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn git() -> Command {
    let mut cmd = Command::new("git");
    // Fail instead of hanging on a credential prompt nobody can see.
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

fn run(cmd: &mut Command) -> Result<String> {
    let out = cmd.stdin(Stdio::null()).output().context("running git")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A display-only description. Handle common single-line and block scalars without
/// interpreting arbitrary YAML or changing the name used by `add`.
fn frontmatter_description(text: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let header: Vec<_> = lines
        .by_ref()
        .take_while(|line| line.trim_end() != "---")
        .collect();
    // A frontmatter section must be closed; do not inspect Markdown body text.
    if !text.lines().skip(1).any(|line| line.trim_end() == "---") {
        return None;
    }
    let (index, value) = header.iter().enumerate().find_map(|(i, line)| {
        line.strip_prefix("description:")
            .map(|value| (i, value.trim()))
    })?;
    let description = if matches!(value, "|" | "|-" | "|+" | ">" | ">-" | ">+") {
        header[index + 1..]
            .iter()
            .take_while(|line| line.is_empty() || line.starts_with(' ') || line.starts_with('\t'))
            .map(|line| line.trim())
            .collect::<Vec<_>>()
            .join(" ")
    } else if let Some(quoted) = value.strip_prefix('\'') {
        let mut value = String::new();
        let mut chars = quoted.chars().peekable();
        loop {
            match chars.next()? {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    value.push('\'');
                }
                '\'' => {
                    let tail: String = chars.collect();
                    let tail = tail.trim();
                    if !tail.is_empty() && !tail.starts_with('#') {
                        return None;
                    }
                    break value;
                }
                c => value.push(c),
            }
        }
    } else if value.starts_with('"') {
        // TOML basic strings share the common YAML double-quoted escapes.
        let doc: toml::Table = format!("description = {value}").parse().ok()?;
        doc.get("description")?.as_str()?.to_string()
    } else {
        if value.starts_with(['[', '{', '&', '*', '!', '|', '>']) {
            return None;
        }
        value
            .split_once(" #")
            .map_or(value, |(text, _)| text)
            .to_string()
    };
    let description = description.split_whitespace().collect::<Vec<_>>().join(" ");
    (!description.is_empty()).then_some(description)
}

/// Ignore hidden mirrors only when the same skill name exists outside hidden folders.
/// Unique hidden skills (for example .curated collections) remain discoverable.
pub fn prefer_visible_skills(found: &mut Vec<Candidate>) {
    let hidden = |c: &Candidate| c.subdir.split('/').any(|part| part.starts_with('.'));
    let visible: std::collections::BTreeSet<_> = found
        .iter()
        .filter(|c| !hidden(c))
        .map(|c| c.name.clone())
        .collect();
    found.retain(|c| !hidden(c) || !visible.contains(&c.name));
    found.sort_by(|a, b| a.subdir.cmp(&b.subdir));
}

/// Discover a local collection without following directory or document symlinks.
pub fn local_candidates(root: &Path) -> Result<Vec<Candidate>> {
    fn visit(root: &Path, dir: &Path, found: &mut Vec<Candidate>) -> Result<()> {
        let mut entries = fs::read_dir(dir)
            .with_context(|| format!("cannot read local collection {}", dir.display()))?
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let kind = entry.file_type()?;
            if kind.is_dir() && entry.file_name() != ".git" {
                visit(root, &entry.path(), found)?;
            } else if kind.is_file() && entry.file_name() == "SKILL.md" {
                let text = fs::read_to_string(entry.path())
                    .with_context(|| format!("cannot read {}", entry.path().display()))?;
                let subdir = dir
                    .strip_prefix(root)?
                    .to_str()
                    .context("local skill path is not UTF-8")?
                    .to_owned();
                let dir_name = dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("local skill directory name is not UTF-8")?
                    .to_owned();
                found.push(Candidate {
                    subdir,
                    name: frontmatter_name(&text).unwrap_or_else(|| dir_name.clone()),
                    dir_name,
                    description: frontmatter_description(&text),
                });
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    visit(root, root, &mut found)?;
    prefer_visible_skills(&mut found);
    Ok(found)
}

#[test]
fn fetch_serializes_aliases_of_one_cache_only() {
    use std::sync::TryLockError;

    let git = Git::new(PathBuf::from("repos"));
    let alias = git.repo_dir("git@example.org:team/tools.git");
    let same = git.fetch_lock(&alias);
    let other = git.fetch_lock(&git.repo_dir("https://example.org/team/other"));
    git.with_cache("https://example.org/team/tools", |repo| {
        assert_eq!(repo, alias);
        assert!(matches!(same.try_lock(), Err(TryLockError::WouldBlock)));
        assert!(other.try_lock().is_ok());
    });
    assert!(same.try_lock().is_ok());
}
