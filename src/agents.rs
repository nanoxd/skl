use std::path::PathBuf;

use anyhow::{Result, bail};

use crate::paths::Paths;

use Location::*;

// Config entries follow XDG_CONFIG_HOME. Others are relative to home or the project root.
enum Location {
    Both(&'static str),
    Split(&'static str, &'static str),
    Config(&'static str, &'static str),
    Project(&'static str),
}

const SHARED: &str = ".agents/skills";
const SPECS: &[(&str, Location)] = &[
    ("adal", Both(".adal/skills")),
    ("aider-desk", Both(".aider-desk/skills")),
    ("amp", Config("agents/skills", SHARED)),
    ("antigravity", Split(".gemini/antigravity/skills", SHARED)),
    (
        "antigravity-cli",
        Split(".gemini/antigravity-cli/skills", SHARED),
    ),
    ("astrbot", Split(".astrbot/data/skills", "data/skills")),
    ("augment", Both(".augment/skills")),
    ("autohand-code", Both(".autohand/skills")),
    ("bob", Both(".bob/skills")),
    ("claude-code", Both(".claude/skills")),
    ("cline", Both(SHARED)),
    ("codearts-agent", Both(".codeartsdoer/skills")),
    ("codebuddy", Both(".codebuddy/skills")),
    ("codemaker", Both(".codemaker/skills")),
    ("codestudio", Both(".codestudio/skills")),
    ("codex", Both(SHARED)),
    ("command-code", Both(".commandcode/skills")),
    ("continue", Both(".continue/skills")),
    (
        "cortex",
        Split(".snowflake/cortex/skills", ".cortex/skills"),
    ),
    ("crush", Split(".config/crush/skills", ".crush/skills")),
    ("cursor", Split(".cursor/skills", SHARED)),
    ("deepagents", Split(".deepagents/agent/skills", SHARED)),
    ("devin", Config("devin/skills", ".devin/skills")),
    ("dexto", Both(SHARED)),
    ("droid", Split(".factory/skills", SHARED)),
    ("eve", Project("agent/skills")),
    ("firebender", Split(".firebender/skills", SHARED)),
    ("forgecode", Both(".forge/skills")),
    ("fx", Both(SHARED)),
    ("gemini-cli", Split(".gemini/skills", SHARED)),
    ("github-copilot", Split(".copilot/skills", SHARED)),
    ("goose", Config("goose/skills", ".goose/skills")),
    ("grok", Both(".grok/skills")),
    ("hermes-agent", Both(".hermes/skills")),
    ("iflow-cli", Both(".iflow/skills")),
    ("inference-sh", Both(".inferencesh/skills")),
    ("jazz", Both(".jazz/skills")),
    ("junie", Both(".junie/skills")),
    ("kilo", Split(".kilo/skills", SHARED)),
    (
        "kimchi",
        Split(".config/kimchi/harness/skills", ".kimchi/skills"),
    ),
    ("kimi-code-cli", Both(SHARED)),
    ("kiro-cli", Both(".kiro/skills")),
    ("kode", Both(".kode/skills")),
    ("lingma", Both(".lingma/skills")),
    ("loaf", Both(SHARED)),
    ("mcpjam", Both(".mcpjam/skills")),
    ("minimax-code", Both(".minimax/skills")),
    ("mistral-vibe", Both(".vibe/skills")),
    ("moxby", Both(".moxby/skills")),
    ("mux", Both(".mux/skills")),
    ("neovate", Both(".neovate/skills")),
    ("ona", Both(".ona/skills")),
    ("openclaw", Split(".openclaw/skills", "skills")),
    ("opencode", Config("opencode/skills", SHARED)),
    ("openhands", Both(".openhands/skills")),
    ("pi", Both(SHARED)),
    ("pochi", Both(".pochi/skills")),
    ("posit-assistant", Both(".posit/assistant/skills")),
    ("promptscript", Project(SHARED)),
    ("qoder", Both(".qoder/skills")),
    ("qoder-cn", Split(".qoder-cn/skills", ".qoder/skills")),
    ("qwen-code", Both(".qwen/skills")),
    ("reasonix", Both(".reasonix/skills")),
    ("replit", Config("agents/skills", SHARED)),
    ("roo", Both(".roo/skills")),
    ("rovodev", Both(".rovodev/skills")),
    ("sarvam-code", Both(SHARED)),
    ("tabnine-cli", Both(".tabnine/agent/skills")),
    ("terramind", Both(".terramind/skills")),
    ("tinycloud", Both(".tinycloud/skills")),
    ("trae", Both(".trae/skills")),
    ("trae-cn", Split(".trae-cn/skills", ".trae/skills")),
    ("universal", Config("agents/skills", SHARED)),
    ("warp", Both(SHARED)),
    (
        "windsurf",
        Split(".codeium/windsurf/skills", ".windsurf/skills"),
    ),
    ("zcode", Both(".zcode/skills")),
    ("zed", Both(SHARED)),
    ("zencoder", Both(".zencoder/skills")),
    ("zenflow", Both(".zencoder/skills")),
];

// Compare registry entries before resolving XDG_CONFIG_HOME. Two unrelated
// harnesses may happen to resolve to the same path on one machine.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Directory {
    Relative(&'static str),
    Xdg(&'static str),
}

impl Directory {
    pub fn path(self, paths: &Paths) -> PathBuf {
        match self {
            Self::Relative(d) => paths.project.as_ref().unwrap_or(&paths.home).join(d),
            Self::Xdg(d) => config_home(paths).join(d),
        }
    }
}

pub fn known(paths: &Paths) -> impl Iterator<Item = (&'static str, Directory)> {
    SPECS.iter().filter_map(move |&(id, ref location)| {
        let dir = match (&paths.project, location) {
            (Some(_), Both(d) | Split(_, d) | Config(_, d) | Project(d))
            | (None, Both(d) | Split(d, _)) => Directory::Relative(d),
            (None, Config(d, _)) => Directory::Xdg(d),
            (None, Project(_)) => return None,
        };
        Some((id, dir))
    })
}

pub const DEFAULT: &[&str] = &["claude-code", "codex"];

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Agent {
    pub id: String,
    pub dir: PathBuf,
}

pub fn resolve(id: &str, paths: &Paths) -> Result<Agent> {
    if let Some((_, dir)) = known(paths).find(|(known, _)| *known == id) {
        return Ok(Agent {
            id: id.into(),
            dir: dir.path(paths),
        });
    }
    if id.starts_with(['~', '/']) || (paths.project.is_some() && id.starts_with("./")) {
        return Ok(Agent {
            id: id.into(),
            dir: paths.expand(id),
        });
    }
    let names: Vec<_> = known(paths).map(|(name, _)| name).collect();
    bail!(
        "unknown agent `{id}`: use one of {} or a path starting with ~ or / (also ./ in project scope)",
        names.join(", ")
    )
}

fn config_home(paths: &Paths) -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| paths.home.join(".config"))
}

/// Configuration directories are hints, not proof that a harness is installed.
pub fn detect(paths: &Paths) -> Vec<Agent> {
    let all: Vec<_> = known(paths).collect();
    let base = paths.project.as_ref().unwrap_or(&paths.home);
    let mut detected = Vec::new();
    for &(id, location) in &all {
        let directory = location.path(paths);
        let config = match id {
            "codex" => base.join(".codex"),
            "cline" => base.join(".cline"),
            "pi" => base.join(".pi/agent"),
            "zed" if paths.project.is_none() => config_home(paths).join("zed"),
            "zed" => base.join(".zed"),
            "cursor" if paths.project.is_some() => base.join(".cursor"),
            "openclaw" if paths.project.is_some() => base.join("skills"),
            _ if all.iter().filter(|(_, dir)| *dir == location).count() > 1 => continue,
            _ => match directory.parent() {
                Some(parent) => parent.to_path_buf(),
                None => continue,
            },
        };
        if config.is_dir() {
            detected.push(Agent {
                id: id.into(),
                dir: directory,
            });
        }
    }
    detected
}
