use std::collections::HashSet;

use serde::Deserialize;

use crate::{Error, Result};

pub const DEFAULT_INSTRUCTIONS: &str = "Use the playbook skill.";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    /// Jira Cloud host, e.g. `acme.atlassian.net`.
    pub site: String,
    /// The integration user's email; with `token` it identifies the agent's own account.
    pub user: String,
    pub token: Secret,
    pub webhook_secret: Secret,
    /// When an issue starts its workspace; defaults to `{"assignee": true}`.
    #[serde(default)]
    pub start: Option<Start>,
    /// Workspace instructions for projects without their own; defaults to [`DEFAULT_INSTRUCTIONS`].
    #[serde(default)]
    pub instructions: Option<String>,
    pub projects: Vec<Project>,
}

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Start {
    /// Start when the issue is assigned to the integration user.
    #[serde(default)]
    pub assignee: bool,
    /// Start when the issue has this label.
    #[serde(default)]
    pub label: Option<String>,
}

impl Default for Start {
    fn default() -> Self {
        Self {
            assignee: true,
            label: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Secret {
    pub env: String,
}

impl Secret {
    pub fn resolve(&self, lookup: &impl Fn(&str) -> Option<String>) -> Result<String> {
        lookup(&self.env)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| Error::Config(format!("secret env {} is missing or empty", self.env)))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub project: String,
    pub namespace: String,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    start: Option<Start>,
}

impl Project {
    /// The instructions its new workspaces get: the project's, else the global ones, else the default.
    pub fn instructions<'a>(&'a self, global: Option<&'a str>) -> &'a str {
        self.instructions
            .as_deref()
            .or(global)
            .unwrap_or(DEFAULT_INSTRUCTIONS)
    }

    /// The project's start rule, else the global one, else assignee only.
    pub fn start(&self, global: Option<&Start>) -> Start {
        self.start
            .clone()
            .or_else(|| global.cloned())
            .unwrap_or_default()
    }
}

/// Jira project keys: an uppercase letter, then uppercase letters, digits or `_`.
pub fn valid_project_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_uppercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

impl Config {
    pub fn parse(json: &str) -> Result<Self> {
        let config: Self = serde_json::from_str(json).map_err(|e| Error::Config(e.to_string()))?;
        let site = config.site.as_bytes();
        if site.is_empty()
            || site.len() > 253
            || !config.site.contains('.')
            || config.site.starts_with(['.', '-'])
            || config.site.ends_with(['.', '-'])
            || !site
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"-.".contains(b))
        {
            return Err(Error::Config(
                "site must be a host name such as acme.atlassian.net".into(),
            ));
        }
        if config.user.trim().is_empty() {
            return Err(Error::Config("user must not be empty".into()));
        }
        if config.projects.is_empty() {
            return Err(Error::Config("projects must not be empty".into()));
        }
        let too_long = |i: &Option<String>| {
            i.as_deref()
                .is_some_and(|i| i.encode_utf16().count() > 100_000)
        };
        if too_long(&config.instructions)
            || config.projects.iter().any(|p| too_long(&p.instructions))
        {
            return Err(Error::Config(
                "instructions must be at most 100000 characters".into(),
            ));
        }
        let mut projects = HashSet::new();
        for project in &config.projects {
            if !valid_project_key(&project.project) {
                return Err(Error::Config(format!(
                    "invalid project key: {}",
                    project.project
                )));
            }
            if !projects.insert(project.project.as_str()) {
                return Err(Error::Config(format!(
                    "duplicate project: {}",
                    project.project
                )));
            }
            let ns = project.namespace.as_bytes();
            if ns.is_empty()
                || ns.len() > 63
                || !(ns[0].is_ascii_lowercase() || ns[0].is_ascii_digit())
                || !ns
                    .iter()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
            {
                return Err(Error::Config(format!(
                    "invalid namespace for {}",
                    project.project
                )));
            }
            let start = project.start(config.start.as_ref());
            if let Some(label) = &start.label {
                if label.is_empty() || label.len() > 255 || label.chars().any(char::is_whitespace) {
                    return Err(Error::Config(format!(
                        "invalid start label for {}",
                        project.project
                    )));
                }
            }
            if !start.assignee && start.label.is_none() {
                return Err(Error::Config(format!(
                    "start for {} needs assignee or label, or no issue would ever start",
                    project.project
                )));
            }
        }
        Ok(config)
    }

    pub fn project(&self, key: &str) -> Option<&Project> {
        self.projects.iter().find(|p| p.project == key)
    }
}
