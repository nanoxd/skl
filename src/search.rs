//! Read-only skills.sh catalog search, independent of local configuration.
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::json;

const ENDPOINT: &str = "https://skills.sh/api/search";
const MAX_BODY: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct Response {
    skills: Vec<Skill>,
}

#[derive(Deserialize)]
struct Skill {
    name: String,
    source: String,
    installs: u64,
}

impl Skill {
    fn install_command(&self) -> String {
        format!("skl add {} --skill={}", self.source, self.name)
    }
}

fn valid_owner(owner: &str) -> bool {
    owner.len() <= 39
        && owner
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn valid_source(source: &str) -> Option<&str> {
    let (owner, repo) = source.split_once('/')?;
    let ok = valid_owner(owner)
        && !repo.is_empty()
        && repo.len() <= 100
        && !matches!(repo, "." | "..")
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    ok.then_some(owner)
}

pub fn run(query: &[String], owner: Option<&str>, limit: u16, as_json: bool) -> Result<bool> {
    let query = query.join(" ").trim().to_owned();
    ensure!(
        (1..=1024).contains(&query.len()),
        "search query must contain 1–1024 bytes"
    );
    ensure!(
        (1..=100).contains(&limit),
        "search --limit must be between 1 and 100"
    );
    let owner = owner.map(|o| o.trim().to_ascii_lowercase());
    if owner.as_deref().is_some_and(|o| !valid_owner(o)) {
        bail!("search --owner must be a valid GitHub owner");
    }
    let body = fetch(&query, owner.as_deref(), limit)?;
    let response: Response = serde_json::from_slice(&body).map_err(|error| {
        anyhow::anyhow!(
            "invalid search response at line {}, column {}: expected skills with name, source and nonnegative integer installs",
            error.line(),
            error.column()
        )
    })?;
    let mut skills = parse_results(response.skills, owner.as_deref())?;
    skills.sort_by(|a, b| {
        b.installs
            .cmp(&a.installs)
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| a.name.cmp(&b.name))
    });
    skills.truncate(usize::from(limit));
    if as_json {
        let skills: Vec<_> = skills
            .iter()
            .map(|s| {
                json!({
                    "name": s.name, "source": s.source, "installs": s.installs,
                    "install_command": s.install_command()
                })
            })
            .collect();
        crate::json::emit(
            "search",
            "ok",
            json!({
                "query": query, "owner": owner, "limit": limit, "skills": skills,
            }),
            json!([]),
        )?;
    } else if skills.is_empty() {
        println!("No skills found.");
    } else {
        for skill in skills {
            println!(
                "{}/{} ({} installs)\n  {}",
                skill.source,
                skill.name,
                skill.installs,
                skill.install_command()
            );
        }
    }
    Ok(true)
}

fn fetch(query: &str, owner: Option<&str>, limit: u16) -> Result<Vec<u8>> {
    let endpoint = match std::env::var("SKL_SEARCH_URL") {
        Ok(endpoint) => endpoint,
        Err(std::env::VarError::NotPresent) => ENDPOINT.into(),
        Err(_) => bail!("SKL_SEARCH_URL must be valid UTF-8"),
    };
    if !endpoint.starts_with("https://") && !endpoint.starts_with("http://") {
        bail!("SKL_SEARCH_URL must be an HTTP or HTTPS search endpoint");
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .max_redirects(3)
        .build()
        .into();
    let mut request = agent
        .get(&endpoint)
        .header("Accept", "application/json")
        .query("q", query)
        .query("limit", limit.to_string());
    if let Some(owner) = owner {
        request = request.query("owner", owner);
    }
    let mut response = request.call().context("search request failed")?;
    if !response.status().is_success() {
        bail!(
            "search endpoint returned HTTP {}",
            response.status().as_u16()
        );
    }
    response
        .body_mut()
        .with_config()
        .limit(MAX_BODY)
        .read_to_vec()
        .context("could not read search response (maximum 1 MiB)")
}

fn parse_results(remote: Vec<Skill>, owner_filter: Option<&str>) -> Result<Vec<Skill>> {
    let mut skills = Vec::new();
    for skill in remote {
        let (name, source) = (&skill.name, &skill.source);
        // Never echo arbitrary remote terminal sequences or turn them into commands.
        // Validate the original identity instead of sanitizing it into a different skill.
        let Some(src_owner) = valid_source(source)
            .filter(|_| name.len() <= 200 && crate::manifest::validate_name(name).is_ok())
        else {
            bail!(
                "invalid search result: expected a GitHub owner/repository and a valid skill name"
            );
        };
        if owner_filter.is_some_and(|owner| !src_owner.eq_ignore_ascii_case(owner)) {
            continue;
        }
        skills.push(skill);
    }
    Ok(skills)
}
