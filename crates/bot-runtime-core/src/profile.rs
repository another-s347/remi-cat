use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const EMBEDDED_AGENT_PROFILES: &[(&str, &str)] = &[
    (
        "default.md",
        include_str!("../../../.remi-cat/agents/default.md"),
    ),
    (
        "explorer.md",
        include_str!("../../../.remi-cat/agents/explorer.md"),
    ),
    (
        "remi_diagnostics.md",
        include_str!("../../../.remi-cat/agents/remi_diagnostics.md"),
    ),
];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentModelBindings {
    #[serde(default)]
    pub primary: Option<String>,
    #[serde(default)]
    pub helper: Option<String>,
    #[serde(default)]
    pub vision: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentProfile {
    #[serde(alias = "agent_id")]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub models: AgentModelBindings,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default, alias = "agents")]
    pub delegates: Vec<String>,
    #[serde(default)]
    pub max_turns: Option<usize>,
    #[serde(default = "default_persistent_sessions", alias = "persistent")]
    pub persistent_sessions: bool,
    #[serde(skip)]
    pub system_prompt: String,
}

fn default_persistent_sessions() -> bool {
    true
}

#[derive(Debug, Clone)]
pub struct AgentRegistry {
    dir: PathBuf,
    profiles: HashMap<String, AgentProfile>,
}

// Only the body follows the bundled version. Never replace a user's file,
// model bindings, tool allowlist, delegates, or a customized prompt.
const BUILTIN_MARKER: &str = "# remi-builtin-prompt-sha256: ";

fn prompt_digest(body: &str) -> String {
    format!("{:x}", Sha256::digest(body.trim().replace("\r\n", "\n")))
}

// Exact bodies shipped before new installations began recording a digest.
fn legacy_body(id: &str, digest: &str) -> bool {
    match id {
        "default" => matches!(
            digest,
            "a4743675510fef58cc5bc8fafaaa9a739b2e157b624487edf80376a3ea16994f"
                | "0d240cd187339e49a270c628eecfe0d079f667d285edd4f3b4d5a43bccf9e30a"
                | "f24c6c65b885e133f2ef5706781880349959f64502af3606201cf7dc25996bae"
                | "060bed47942f3c1e7236606817d003d762d994e1a450287ce4c90263b3b5a03e"
                | "ab74c3c277d414db2ac6be9319247a5ee0e0aa5eef4531414f9e633c88305b21"
        ),
        "explorer" => digest == "5585b104a2bd36ab9e77a30348d560a19bc9611e6ba631f8eb6dc3db7f975036",
        _ => false,
    }
}

fn installed_markdown(contents: &str) -> Result<String> {
    let (_, body) = split_frontmatter(contents)?;
    let marker = format!("---\n{BUILTIN_MARKER}{}", prompt_digest(body));
    Ok(contents.replacen("---", &marker, 1))
}

pub fn install_embedded_agent_profiles(dir: impl AsRef<Path>) -> Result<()> {
    let dir = dir.as_ref();
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating agent profile dir {}", dir.display()))?;
    for (name, contents) in EMBEDDED_AGENT_PROFILES {
        let path = dir.join(name);
        if !path.exists() {
            std::fs::write(&path, installed_markdown(contents)?)
                .with_context(|| format!("writing agent profile {}", path.display()))?;
        }
    }
    Ok(())
}

pub fn embedded_agent_profile(id: &str) -> Result<Option<AgentProfile>> {
    for (_, contents) in EMBEDDED_AGENT_PROFILES {
        let profile = AgentProfile::from_markdown(contents)?;
        if profile.id == id {
            return Ok(Some(profile));
        }
    }
    Ok(None)
}

impl AgentRegistry {
    pub fn load(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        let mut profiles = HashMap::new();
        if dir.exists() {
            for entry in std::fs::read_dir(&dir)
                .with_context(|| format!("reading agent profile dir {}", dir.display()))?
            {
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|value| value.to_str()) != Some("md") {
                    continue;
                }
                let profile = AgentProfile::from_markdown_file(&path)?;
                profiles.insert(profile.id.clone(), profile);
            }
        }
        Ok(Self { dir, profiles })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn get(&self, id: &str) -> Option<&AgentProfile> {
        self.profiles.get(id)
    }

    pub fn profiles(&self) -> impl Iterator<Item = &AgentProfile> {
        self.profiles.values()
    }

    pub fn upsert_markdown(&mut self, file_name: &str, markdown: &str) -> Result<AgentProfile> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating agent profile dir {}", self.dir.display()))?;
        let path = self.dir.join(file_name);
        std::fs::write(&path, markdown)
            .with_context(|| format!("writing agent profile {}", path.display()))?;
        let profile = AgentProfile::from_markdown_file(&path)?;
        self.profiles.insert(profile.id.clone(), profile.clone());
        Ok(profile)
    }
}

impl AgentProfile {
    pub fn from_markdown_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading agent profile {}", path.display()))?;
        let mut profile = Self::from_markdown(&raw)
            .with_context(|| format!("parsing agent profile {}", path.display()))?;
        if let Some((_, template)) = EMBEDDED_AGENT_PROFILES.iter().find(|(name, _)| {
            path.file_name().and_then(|s| s.to_str()) == Some(*name)
                && name.strip_suffix(".md") == Some(&profile.id)
        }) {
            let (frontmatter, _) = split_frontmatter(&raw)?;
            let digest = prompt_digest(&profile.system_prompt);
            let tracked = frontmatter
                .lines()
                .any(|line| line.strip_prefix(BUILTIN_MARKER) == Some(&digest));
            if tracked || legacy_body(&profile.id, &digest) {
                profile.system_prompt = split_frontmatter(template)?.1.trim().to_owned();
            }
        }
        Ok(profile)
    }

    pub fn from_markdown(raw: &str) -> Result<Self> {
        let (frontmatter, body) = split_frontmatter(raw)?;
        let mut profile: AgentProfile =
            serde_yaml::from_str(frontmatter).context("invalid agent YAML frontmatter")?;
        validate_required("id", &profile.id)?;
        if profile.name.trim().is_empty() {
            profile.name = profile.id.clone();
        }
        if profile.max_turns == Some(0) {
            profile.max_turns = None;
        }
        // Retired names may still be present in older profile frontmatter.
        profile.tools.retain(|name| {
            !matches!(
                name.as_str(),
                "todo"
                    | "todo__add"
                    | "todo__list"
                    | "todo__complete"
                    | "todo__update"
                    | "todo__remove"
            )
        });
        profile.system_prompt = body.trim().to_string();
        if profile.system_prompt.is_empty() {
            anyhow::bail!("agent profile system prompt body must not be empty");
        }
        Ok(profile)
    }

    pub fn allows_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|tool| tool == name)
    }
}

fn split_frontmatter(raw: &str) -> Result<(&str, &str)> {
    let raw = raw
        .strip_prefix("---")
        .context("agent profile must start with YAML frontmatter")?;
    let raw = raw.strip_prefix('\n').unwrap_or(raw);
    let Some((frontmatter, body)) = raw.split_once("\n---") else {
        anyhow::bail!("agent profile frontmatter must be closed with ---");
    };
    let body = body.strip_prefix('\n').unwrap_or(body);
    Ok((frontmatter, body))
}

fn validate_required(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        anyhow::bail!("agent profile `{field}` must not be empty");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{embedded_agent_profile, AgentProfile};

    #[test]
    fn installed_prompt_tracks_bundled_body_until_edited() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("default.md");
        let old = super::installed_markdown("---\nid: default\nname: Mine\nmodel: local\ntools: [fs_read, todo__add]\n---\nOld body").unwrap();
        std::fs::write(&path, &old).unwrap();
        super::install_embedded_agent_profiles(&dir).unwrap();
        let loaded = AgentProfile::from_markdown_file(&path).unwrap();
        assert_eq!(
            loaded.system_prompt,
            embedded_agent_profile("default")
                .unwrap()
                .unwrap()
                .system_prompt
        );
        assert_eq!(loaded.model.as_deref(), Some("local"));
        assert_eq!(loaded.name, "Mine");
        assert_eq!(loaded.tools, ["fs_read"]);
        let mut registry = super::AgentRegistry::load(&dir).unwrap();
        let saved = registry.upsert_markdown("default.md", &old).unwrap();
        assert_eq!(saved.system_prompt, loaded.system_prompt);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old);
        std::fs::write(&path, old.replace("Old body", "My instructions")).unwrap();
        assert_eq!(
            AgentProfile::from_markdown_file(&path)
                .unwrap()
                .system_prompt,
            "My instructions"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_frontmatter_and_prompt() {
        let profile = AgentProfile::from_markdown(
            r#"---
id: default
name: Remi
description: General assistant
tools:
  - search
agents:
  - coder
---
You are Remi.
"#,
        )
        .unwrap();
        assert_eq!(profile.id, "default");
        assert_eq!(profile.system_prompt, "You are Remi.");
        assert_eq!(profile.delegates, vec!["coder"]);
        assert!(profile.allows_tool("search"));
        assert!(profile.persistent_sessions);
    }

    #[test]
    fn persistent_sessions_can_be_explicitly_disabled() {
        let profile = AgentProfile::from_markdown(
            r#"---
id: ephemeral
name: Ephemeral
persistent_sessions: false
---
You are ephemeral.
"#,
        )
        .unwrap();
        assert!(!profile.persistent_sessions);
    }

    #[test]
    fn embedded_default_profile_mentions_skill_and_memory_search() {
        let profile = embedded_agent_profile("default")
            .unwrap()
            .expect("default profile should exist");
        assert!(profile.system_prompt.contains("pinned-skill guidance"));
        assert!(profile.system_prompt.contains("scope=\"memory\""));
        assert!(profile.allows_tool("search"));
        assert!(profile.allows_tool("skill__get"));
        assert!(profile.allows_tool("tool_tasks"));
    }

    #[test]
    fn embedded_diagnostics_profile_can_inspect_background_tool_tasks() {
        let profile = embedded_agent_profile("remi_diagnostics")
            .unwrap()
            .expect("diagnostics profile should exist");
        assert!(profile.allows_tool("bash"));
        assert!(profile.allows_tool("tool_tasks"));
    }
}
