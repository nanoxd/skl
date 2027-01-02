//! Manifest commands are trusted programs; resource limits are not a sandbox.
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::export::Snapshot;
use crate::lock::{CommandSkill, Provenance};
use crate::manifest::CommandOrigin;
use crate::paths::Paths;

const PIPE_LIMIT: usize = 8 * 1024 * 1024;
const TREE_LIMIT: u64 = 32 * 1024 * 1024;

pub fn skill_dir(paths: &Paths, name: &str, entry: &CommandSkill) -> PathBuf {
    paths
        .store()
        .join("commands")
        .join(&entry.snapshot.digest)
        .join(name)
}

fn search_path() -> std::ffi::OsString {
    std::env::join_paths(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()))
            .filter(|p| p.is_absolute()),
    )
    .unwrap_or_default()
}

pub fn executable(name: &str) -> Result<Option<PathBuf>> {
    let candidates = if Path::new(name).is_absolute() {
        vec![PathBuf::from(name)]
    } else {
        std::env::split_paths(&search_path())
            .map(|p| p.join(name))
            .collect()
    };
    let mut unavailable = None;
    for path in candidates {
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o111 != 0 => {
                return Ok(Some(path));
            }
            Ok(_) => unavailable = Some(format!("{} is not executable", path.display())),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => unavailable = Some(format!("{}: {err}", path.display())),
        }
    }
    if let Some(message) = unavailable {
        bail!(message);
    }
    Ok(None)
}

/// A command stopped at its deadline, with whatever it had printed to stderr.
#[derive(Debug)]
pub struct TimedOut {
    seconds: u64,
    stderr: String,
}

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "command timed out after {}s", self.seconds)?;
        if !self.stderr.is_empty() {
            write!(f, ": {}", self.stderr)?;
        }
        Ok(())
    }
}

impl std::error::Error for TimedOut {}

struct Process(std::process::Child);
impl Drop for Process {
    fn drop(&mut self) {
        // Children inherit this dedicated group; also close descendant-held pipes.
        if let Ok(pid) = i32::try_from(self.0.id()) {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let _ = self.0.wait();
    }
}

fn nonblocking(pipe: &impl AsRawFd) -> Result<()> {
    let fd = pipe.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn drain(pipe: &mut impl Read, bytes: &mut Vec<u8>) -> Result<bool> {
    let mut buf = [0; 8192];
    for _ in 0..64 {
        match pipe.read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => {
                ensure!(
                    bytes.len() + n <= PIPE_LIMIT,
                    "command output exceeds 8 MiB"
                );
                bytes.extend_from_slice(buf.get(..n).context("invalid pipe read length")?);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(false),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(false)
}

#[derive(Clone, Copy)]
enum Scan {
    Live,
    Final,
}

impl Scan {
    // An exporter may remove scratch files between enumeration and inspection.
    fn inspect<T>(self, result: std::io::Result<T>) -> std::io::Result<Option<T>> {
        match result {
            Err(err) if matches!(self, Self::Live) && err.kind() == ErrorKind::NotFound => Ok(None),
            other => other.map(Some),
        }
    }
}

fn tree_limit(root: &Path, scan: Scan) -> Result<()> {
    fn visit(
        dir: &Path,
        size: &mut u64,
        count: &mut usize,
        depth: usize,
        scan: Scan,
    ) -> Result<()> {
        ensure!(depth <= 64, "command export is too deeply nested");
        let Some(entries) = scan
            .inspect(fs::read_dir(dir))
            .with_context(|| format!("reading command export {}", dir.display()))?
        else {
            return Ok(());
        };
        for entry in entries {
            let Some(entry) = scan.inspect(entry)? else {
                continue;
            };
            let path = entry.path();
            let Some(meta) = scan
                .inspect(fs::symlink_metadata(&path))
                .with_context(|| format!("inspecting command export {}", path.display()))?
            else {
                continue;
            };
            *count += 1;
            *size += meta.len();
            if *count > 4096 || *size > TREE_LIMIT {
                bail!("command export exceeds 32 MiB or 4096 entries");
            }
            if meta.is_dir() {
                visit(&path, size, count, depth + 1, scan)?;
            } else if !meta.is_file() {
                bail!("command export contains a symlink or special file");
            }
        }
        Ok(())
    }
    visit(root, &mut 0, &mut 0, 0, scan)
}

fn run(
    argv: &[String],
    program: &Path,
    cwd: &Path,
    dest: &Path,
    timeout: u64,
    environment: &[&str],
) -> Result<Vec<u8>> {
    let (name, args) = argv
        .split_first()
        .context("command requires an executable")?;
    let mut command = Command::new(program);
    for arg in args {
        if arg == "{output}" {
            command.arg(dest);
        } else {
            command.arg(arg);
        }
    }
    let child = command
        .current_dir(cwd)
        .env_clear()
        .env("PATH", search_path())
        .env("HOME", cwd)
        .env("TMPDIR", cwd)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .envs(
            environment
                .iter()
                .filter_map(|key| Some((key, std::env::var_os(key)?))),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("running {name}"))?;
    let mut process = Process(child);
    let mut stdout = process
        .0
        .stdout
        .take()
        .context("child stdout was not piped")?;
    let mut stderr = process
        .0
        .stderr
        .take()
        .context("child stderr was not piped")?;
    nonblocking(&stdout)?;
    nonblocking(&stderr)?;
    let mut output = Vec::new();
    let mut errors = Vec::new();
    let start = Instant::now();
    loop {
        if start.elapsed() >= Duration::from_secs(timeout) {
            drain(&mut stderr, &mut errors)?;
            return Err(TimedOut {
                seconds: timeout,
                stderr: String::from_utf8_lossy(&errors).trim().to_owned(),
            }
            .into());
        }
        let out_done = drain(&mut stdout, &mut output)?;
        let err_done = drain(&mut stderr, &mut errors)?;
        tree_limit(cwd, Scan::Live)?;
        if let Some(status) = process.0.try_wait()? {
            if !status.success() {
                // Read any final stderr without waiting on inherited pipes.
                drain(&mut stderr, &mut errors)?;
                return Err(anyhow::anyhow!(
                    "{}",
                    String::from_utf8_lossy(&errors).trim()
                ))
                .context(status)
                .context("command failed");
            }
            if out_done && err_done {
                tree_limit(cwd, Scan::Final)?;
                return Ok(output);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A missing executable is distinct from a failed probe.
pub fn probe(argv: &[String], environment: &[&str]) -> Result<Option<String>> {
    let first = argv
        .first()
        .context("probe command requires an executable")?;
    let Some(program) = executable(first)? else {
        return Ok(None);
    };
    let stage = tempfile::tempdir()?;
    let output = run(
        argv,
        &program,
        stage.path(),
        &stage.path().join("output"),
        30,
        environment,
    )?;
    Ok(Some(String::from_utf8(output)?.trim().to_owned()))
}

/// Runs an export command that writes into `dest`, within `cwd`'s limits.
pub fn export(origin: &CommandOrigin, cwd: &Path, dest: &Path, environment: &[&str]) -> Result<()> {
    let name = origin.program()?;
    let program = executable(name)?.with_context(|| format!("{name} is unavailable"))?;
    run(
        &origin.command,
        &program,
        cwd,
        dest,
        origin.timeout,
        environment,
    )?;
    tree_limit(cwd, Scan::Final)
}

/// The trimmed output of the optional version probe, recorded as provenance.
pub fn version(origin: &CommandOrigin, environment: &[&str]) -> Result<String> {
    let Some(argv) = &origin.version_command else {
        return Ok(String::new());
    };
    let first = argv
        .first()
        .context("version-command requires an executable")?;
    let program = executable(first)?.context("version-command executable is unavailable")?;
    let probe = tempfile::tempdir()?;
    Ok(String::from_utf8(run(
        argv,
        &program,
        probe.path(),
        &probe.path().join("output"),
        origin.timeout,
        environment,
    )?)?
    .trim()
    .to_owned())
}

/// None means the producer is not installed. All execution/validation failures
/// are errors, including a missing optional version probe.
pub fn import(origin: &CommandOrigin) -> Result<Option<(CommandSkill, Snapshot)>> {
    let Some(program) = executable(origin.program()?)? else {
        return Ok(None);
    };
    let stage = tempfile::tempdir()?;
    let dest = stage.path().join("output");
    let output = run(
        &origin.command,
        &program,
        stage.path(),
        &dest,
        origin.timeout,
        &[],
    )?;
    if !origin.command.iter().any(|a| a == "{output}") {
        fs::create_dir(&dest)?;
        let text = String::from_utf8(output).context("skill output is not UTF-8")?;
        fs::write(dest.join("SKILL.md"), text)?;
    }
    if !fs::symlink_metadata(&dest)?.is_dir()
        || !fs::symlink_metadata(dest.join("SKILL.md"))?.is_file()
    {
        bail!("command must produce a directory with a regular-file SKILL.md");
    }
    tree_limit(&dest, Scan::Final)?;
    let skill = dest.join("SKILL.md");
    let text = fs::read_to_string(&skill)?;
    if text.trim().is_empty() || text.contains('\0') {
        bail!("SKILL.md must contain nonempty text without NUL bytes");
    }
    let normalized = crate::export::normalize_frontmatter(&text);
    if text != normalized {
        fs::write(&skill, normalized)?;
    }
    let snapshot = Snapshot::capture(&dest)?;
    let digest = crate::export::content_digest(&dest)?;
    let version = version(origin, &[])?;
    Ok(Some((
        CommandSkill {
            producer: origin.clone(),
            repository: None,
            snapshot: Provenance { version, digest },
        },
        snapshot,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_live_scans_tolerate_disappearing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = dir.path().join("scratch");
        fs::create_dir(&scratch).unwrap();
        let entry = fs::read_dir(dir.path()).unwrap().next().unwrap().unwrap();
        fs::remove_dir(&scratch).unwrap();

        // Reproduce both metadata lookup and descent after enumeration.
        let metadata = || fs::symlink_metadata(entry.path());
        assert!(Scan::Live.inspect(metadata()).unwrap().is_none());
        assert_eq!(
            Scan::Final.inspect(metadata()).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        tree_limit(&scratch, Scan::Live).unwrap();
        let error = tree_limit(&scratch, Scan::Final).unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            ErrorKind::NotFound
        );

        let denied = std::io::Error::from(ErrorKind::PermissionDenied);
        assert_eq!(
            Scan::Live.inspect::<()>(Err(denied)).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
    }
}
