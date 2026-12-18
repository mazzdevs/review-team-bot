use crate::cost::{DEFAULT_BUDGET, MAX_BUDGET};
use crate::evidence::{fetch_github_file, safe_path, valid_repo};
use crate::model::model_name;
use crate::{credential_check, digest, read_bounded, strip_example_section, valid_sha, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_DOC_BYTES: usize = 64 * 1024;
const MAX_AGENTS: usize = 16;
const DEFAULT_MAX_OUTPUT_TOKENS: usize = 4000;
const DEFAULT_PASS_SCORE: u8 = 8;
const DEFAULT_BLOCKING: bool = true;
pub const DEFAULT_TIMEOUT_SECONDS: u64 = 180;
pub const DEFAULT_GATE_MODEL: &str = "google/gemini-decision-1";
pub const DEFAULT_GATE_TIMEOUT_SECONDS: u64 = 60;
const MAX_GATE_PROMPT_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentApi {
    #[default]
    Chat,
    Decisions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum ContentSource {
    Inline {
        content: String,
    },
    File {
        path: String,
    },
    Github {
        repo: String,
        revision: String,
        path: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillSpec {
    pub id: String,
    pub source: ContentSource,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdrSpec {
    pub id: String,
    pub title: String,
    pub source: ContentSource,
    #[serde(default)]
    pub strip_examples: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestDefaults {
    #[serde(default)]
    pub api: Option<AgentApi>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    pub pass_score: Option<u8>,
    #[serde(default)]
    pub blocking: Option<bool>,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

fn default_enabled() -> bool {
    true
}

fn default_gate_model() -> String {
    DEFAULT_GATE_MODEL.to_owned()
}

fn default_gate_timeout() -> u64 {
    DEFAULT_GATE_TIMEOUT_SECONDS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicabilityGateSpec {
    #[serde(default = "default_gate_model")]
    pub model: String,
    pub prompt: String,
    #[serde(default = "default_gate_timeout")]
    pub timeout_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    pub id: String,
    pub title: String,
    pub description: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub api: Option<AgentApi>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    pub pass_score: Option<u8>,
    #[serde(default)]
    pub blocking: Option<bool>,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    pub system_prompt: String,
    #[serde(default)]
    pub focus: Vec<String>,
    #[serde(default)]
    pub skills: Vec<SkillSpec>,
    #[serde(default)]
    pub adrs: Vec<AdrSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applicability_gate: Option<ApplicabilityGateSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamManifest {
    #[serde(rename = "$schema", default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub schema_version: u8,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub budget_usd: Option<f64>,
    #[serde(default)]
    pub defaults: ManifestDefaults,
    pub agents: Vec<AgentSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedAgent {
    pub id: String,
    pub title: String,
    pub description: String,
    pub enabled: bool,
    pub api: AgentApi,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub max_output_tokens: usize,
    pub pass_score: u8,
    pub blocking: bool,
    pub timeout_seconds: u64,
    pub system_prompt: String,
    pub focus: Vec<String>,
    pub skills: Vec<SkillSpec>,
    pub adrs: Vec<AdrSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applicability_gate: Option<ApplicabilityGateSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestInfo {
    pub name: String,
    pub source_ref: String,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct LoadedManifest {
    pub manifest: TeamManifest,
    pub info: ManifestInfo,
    pub base_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedDoc {
    pub id: String,
    pub title: String,
    pub source_ref: String,
    pub sha256: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentBundle {
    pub agent: ResolvedAgent,
    pub effective_model: String,
    pub skills: Vec<ResolvedDoc>,
    pub adrs: Vec<ResolvedDoc>,
    #[serde(default)]
    pub gate_estimated_usd: f64,
    pub estimated_usd: f64,
    pub budget_usd: f64,
    pub timeout_seconds: u64,
    pub dry_run: bool,
}

pub fn valid_slug(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn valid_reasoning_effort(effort: &str) -> bool {
    ["none", "minimal", "low", "medium", "high"].contains(&effort)
}

fn validate_source(source: &ContentSource, allow_local_files: bool) -> Result<()> {
    match source {
        ContentSource::Inline { content } => {
            if content.trim().is_empty() || content.len() > MAX_DOC_BYTES {
                return Err("inline skill/ADR content must be non-empty and <= 64 KiB".into());
            }
        }
        ContentSource::File { path } => {
            if !allow_local_files {
                return Err(format!(
                    "remote GitHub manifest cannot reference local file '{path}'"
                ));
            }
            if !safe_path(path) {
                return Err(format!("unsafe local skill/ADR path '{path}'"));
            }
        }
        ContentSource::Github {
            repo,
            revision,
            path,
        } => {
            if !valid_repo(repo) || !valid_sha(revision) || !safe_path(path) {
                return Err(format!(
                    "invalid pinned GitHub reference '{repo}@{revision}:{path}' (revision must be a 40-char commit SHA)"
                ));
            }
        }
    }
    Ok(())
}

fn parse_github_manifest_ref(spec: &str) -> Result<(String, String, String)> {
    let rest = spec
        .strip_prefix("github:")
        .ok_or("expected github:<owner>/<repo>@<40-char-sha>:<path>")?;
    let (repo, after_at) = rest
        .split_once('@')
        .ok_or("expected github:<owner>/<repo>@<40-char-sha>:<path>")?;
    let (revision, path) = after_at
        .split_once(':')
        .ok_or("expected github:<owner>/<repo>@<40-char-sha>:<path>")?;
    if !valid_repo(repo) || !valid_sha(revision) || !safe_path(path) {
        return Err(format!(
            "invalid pinned GitHub manifest reference '{spec}' (revision must be a 40-char commit SHA)"
        ));
    }
    Ok((repo.to_owned(), revision.to_owned(), path.to_owned()))
}

pub fn default_manifest_path() -> PathBuf {
    let cwd_manifest = PathBuf::from("review-team.json");
    if cwd_manifest.is_file() {
        return cwd_manifest;
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(4) {
            let candidate = ancestor.join("review-team.json");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    cwd_manifest
}

impl TeamManifest {
    pub fn validate(&self, allow_local_files: bool) -> Result<()> {
        if self.schema_version != 1 {
            return Err("manifest schema_version must be 1".into());
        }
        if !valid_slug(&self.name) {
            return Err(format!(
                "manifest name '{}' must be lowercase ASCII slug ([a-z][a-z0-9_-]*)",
                self.name
            ));
        }
        if self.description.trim().is_empty() {
            return Err("manifest description must be non-empty".into());
        }
        if let Some(budget) = self.budget_usd {
            if !budget.is_finite() || budget <= 0.0 || budget > MAX_BUDGET {
                return Err(format!(
                    "manifest budget_usd must be > 0.0 and <= {MAX_BUDGET:.2}"
                ));
            }
        }

        if let Some(model) = &self.defaults.model {
            if !model_name(model) {
                return Err(format!("manifest defaults.model '{model}' is invalid"));
            }
        }
        if let Some(effort) = &self.defaults.reasoning_effort {
            if !valid_reasoning_effort(effort) {
                return Err(format!(
                    "manifest defaults.reasoning_effort '{effort}' is invalid"
                ));
            }
        }
        if let Some(tokens) = self.defaults.max_output_tokens {
            if !(256..=16000).contains(&tokens) {
                return Err("manifest defaults.max_output_tokens must be in 256..=16000".into());
            }
        }
        if let Some(score) = self.defaults.pass_score {
            if !(1..=10).contains(&score) {
                return Err("manifest defaults.pass_score must be in 1..=10".into());
            }
        }
        if let Some(timeout) = self.defaults.timeout_seconds {
            if !(30..=1800).contains(&timeout) {
                return Err("manifest defaults.timeout_seconds must be in 30..=1800".into());
            }
        }

        if self.agents.is_empty() || self.agents.len() > MAX_AGENTS {
            return Err(format!("manifest must define 1..={MAX_AGENTS} agents"));
        }

        let mut agent_ids = HashSet::new();
        for agent in &self.agents {
            if !valid_slug(&agent.id) {
                return Err(format!(
                    "agent id '{}' must be lowercase ASCII slug ([a-z][a-z0-9_-]*)",
                    agent.id
                ));
            }
            if !agent_ids.insert(agent.id.as_str()) {
                return Err(format!("duplicate agent id '{}' in manifest", agent.id));
            }
            if agent.title.trim().is_empty()
                || agent.description.trim().is_empty()
                || agent.system_prompt.trim().is_empty()
            {
                return Err(format!(
                    "agent '{}' must have non-empty title, description, and system_prompt",
                    agent.id
                ));
            }
            if let Some(model) = &agent.model {
                if !model_name(model) {
                    return Err(format!("agent '{}' has invalid model '{model}'", agent.id));
                }
            }
            if let Some(effort) = &agent.reasoning_effort {
                if !valid_reasoning_effort(effort) {
                    return Err(format!(
                        "agent '{}' has invalid reasoning_effort '{effort}'",
                        agent.id
                    ));
                }
            }
            if let Some(tokens) = agent.max_output_tokens {
                if !(256..=16000).contains(&tokens) {
                    return Err(format!(
                        "agent '{}' max_output_tokens must be in 256..=16000",
                        agent.id
                    ));
                }
            }
            if let Some(score) = agent.pass_score {
                if !(1..=10).contains(&score) {
                    return Err(format!("agent '{}' pass_score must be in 1..=10", agent.id));
                }
            }
            if let Some(timeout) = agent.timeout_seconds {
                if !(30..=1800).contains(&timeout) {
                    return Err(format!(
                        "agent '{}' timeout_seconds must be in 30..=1800",
                        agent.id
                    ));
                }
            }
            if agent.focus.len() > 24 || agent.skills.len() > 16 || agent.adrs.len() > 32 {
                return Err(format!(
                    "agent '{}' exceeds focus/skills/adrs count limits",
                    agent.id
                ));
            }
            let mut skill_ids = HashSet::new();
            for skill in &agent.skills {
                if skill.id.trim().is_empty() || !skill_ids.insert(skill.id.as_str()) {
                    return Err(format!(
                        "agent '{}' has empty or duplicate skill id '{}'",
                        agent.id, skill.id
                    ));
                }
                validate_source(&skill.source, allow_local_files)?;
            }
            let mut adr_ids = HashSet::new();
            for adr in &agent.adrs {
                if adr.id.trim().is_empty()
                    || adr.title.trim().is_empty()
                    || !adr_ids.insert(adr.id.as_str())
                {
                    return Err(format!(
                        "agent '{}' has empty or duplicate ADR id '{}'",
                        agent.id, adr.id
                    ));
                }
                validate_source(&adr.source, allow_local_files)?;
            }
            if let Some(gate) = &agent.applicability_gate {
                if !model_name(&gate.model) {
                    return Err(format!(
                        "agent '{}' has invalid applicability_gate.model '{}'",
                        agent.id, gate.model
                    ));
                }
                if gate.prompt.trim().is_empty() || gate.prompt.len() > MAX_GATE_PROMPT_BYTES {
                    return Err(format!(
                        "agent '{}' applicability_gate.prompt must be non-empty and <= {MAX_GATE_PROMPT_BYTES} bytes",
                        agent.id
                    ));
                }
                if !(30..=300).contains(&gate.timeout_seconds) {
                    return Err(format!(
                        "agent '{}' applicability_gate.timeout_seconds must be in 30..=300",
                        agent.id
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn effective_budget(&self, cli_override: Option<f64>) -> Result<f64> {
        let budget = cli_override.or(self.budget_usd).unwrap_or(DEFAULT_BUDGET);
        if !budget.is_finite() || budget <= 0.0 || budget > MAX_BUDGET {
            return Err(format!("budget must be > 0.0 and <= {MAX_BUDGET:.2}"));
        }
        Ok(budget)
    }

    pub fn resolve_all_agents(&self) -> Vec<ResolvedAgent> {
        self.agents
            .iter()
            .map(|a| ResolvedAgent {
                id: a.id.clone(),
                title: a.title.clone(),
                description: a.description.clone(),
                enabled: a.enabled,
                api: a.api.or(self.defaults.api).unwrap_or(AgentApi::Chat),
                model: a.model.clone().or_else(|| self.defaults.model.clone()),
                reasoning_effort: a
                    .reasoning_effort
                    .clone()
                    .or_else(|| self.defaults.reasoning_effort.clone()),
                max_output_tokens: a
                    .max_output_tokens
                    .or(self.defaults.max_output_tokens)
                    .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS),
                pass_score: a
                    .pass_score
                    .or(self.defaults.pass_score)
                    .unwrap_or(DEFAULT_PASS_SCORE),
                blocking: a
                    .blocking
                    .or(self.defaults.blocking)
                    .unwrap_or(DEFAULT_BLOCKING),
                timeout_seconds: a
                    .timeout_seconds
                    .or(self.defaults.timeout_seconds)
                    .unwrap_or(DEFAULT_TIMEOUT_SECONDS),
                system_prompt: a.system_prompt.clone(),
                focus: a.focus.clone(),
                skills: a.skills.clone(),
                adrs: a.adrs.clone(),
                applicability_gate: a.applicability_gate.clone(),
            })
            .collect()
    }

    pub fn select_agents(&self, requested_ids: &[String]) -> Result<Vec<ResolvedAgent>> {
        let resolved = self.resolve_all_agents();
        if requested_ids.is_empty() {
            let active: Vec<ResolvedAgent> = resolved.into_iter().filter(|a| a.enabled).collect();
            if active.is_empty() {
                return Err(format!(
                    "manifest '{}' has no enabled agents; enable one or pass --agent <id>",
                    self.name
                ));
            }
            return Ok(active);
        }

        let known: HashSet<&str> = resolved.iter().map(|a| a.id.as_str()).collect();
        let mut wanted = HashSet::new();
        for id in requested_ids {
            if !known.contains(id.as_str()) {
                return Err(format!(
                    "agent '{}' not found in manifest '{}'",
                    id, self.name
                ));
            }
            if !wanted.insert(id.as_str()) {
                return Err(format!("duplicate --agent '{id}'"));
            }
        }
        Ok(resolved
            .into_iter()
            .filter(|a| wanted.contains(a.id.as_str()))
            .collect())
    }
}

impl LoadedManifest {
    pub fn load(spec: Option<&str>) -> Result<Self> {
        match spec {
            Some(s) if s.starts_with("github:") => {
                let (repo, revision, path) = parse_github_manifest_ref(s)?;
                let raw = fetch_github_file(&repo, &revision, &path)?;
                if raw.len() > MAX_MANIFEST_BYTES {
                    return Err(format!(
                        "remote manifest {s} exceeds {MAX_MANIFEST_BYTES} bytes"
                    ));
                }
                credential_check(&raw)?;
                let manifest: TeamManifest = serde_json::from_str(&raw)
                    .map_err(|e| format!("invalid manifest JSON {s}: {e}"))?;
                manifest.validate(false)?;
                let sha256 = digest(raw.as_bytes())?;
                Ok(Self {
                    info: ManifestInfo {
                        name: manifest.name.clone(),
                        source_ref: s.to_owned(),
                        sha256,
                    },
                    manifest,
                    base_dir: None,
                })
            }
            _ => {
                let path = spec
                    .map(PathBuf::from)
                    .unwrap_or_else(default_manifest_path);
                let raw = read_bounded(&path, MAX_MANIFEST_BYTES)?;
                credential_check(&raw)?;
                let manifest: TeamManifest = serde_json::from_str(&raw)
                    .map_err(|e| format!("invalid manifest JSON {}: {e}", path.display()))?;
                manifest.validate(true)?;
                let sha256 = digest(raw.as_bytes())?;
                let base_dir = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                Ok(Self {
                    info: ManifestInfo {
                        name: manifest.name.clone(),
                        source_ref: path.display().to_string(),
                        sha256,
                    },
                    manifest,
                    base_dir: Some(base_dir),
                })
            }
        }
    }
}

impl ResolvedAgent {
    pub fn resolve_model(
        &self,
        global_override: Option<&str>,
        per_agent_overrides: &HashMap<String, String>,
    ) -> Result<String> {
        let env_model = std::env::var("REVIEW_TEAM_MODEL").ok();
        let pi_model = (std::env::var("PI_PROVIDER").as_deref() == Ok("openrouter"))
            .then(|| std::env::var("PI_MODEL").ok())
            .flatten();
        let chosen = per_agent_overrides
            .get(&self.id)
            .map(String::as_str)
            .or(global_override)
            .or_else(|| env_model.as_deref().filter(|s| !s.trim().is_empty()))
            .or(self.model.as_deref())
            .or_else(|| pi_model.as_deref().filter(|s| !s.trim().is_empty()))
            .ok_or_else(|| {
                format!(
                    "no model configured for agent '{}'; set model in manifest or pass --model/--model-for",
                    self.id
                )
            })?
            .trim()
            .to_owned();
        if !model_name(&chosen) {
            return Err(format!(
                "invalid resolved model '{chosen}' for agent '{}'",
                self.id
            ));
        }
        Ok(chosen)
    }

    pub fn resolve_docs(
        &self,
        base_dir: Option<&Path>,
    ) -> Result<(Vec<ResolvedDoc>, Vec<ResolvedDoc>)> {
        let mut skills = Vec::with_capacity(self.skills.len());
        for skill in &self.skills {
            let (source_ref, content) = resolve_source(&skill.source, base_dir, false)?;
            credential_check(&content)?;
            let sha256 = digest(content.as_bytes())?;
            skills.push(ResolvedDoc {
                id: skill.id.clone(),
                title: skill.id.clone(),
                source_ref,
                sha256,
                content,
            });
        }

        let mut adrs = Vec::with_capacity(self.adrs.len());
        for adr in &self.adrs {
            let (source_ref, content) = resolve_source(&adr.source, base_dir, adr.strip_examples)?;
            credential_check(&content)?;
            let sha256 = digest(content.as_bytes())?;
            adrs.push(ResolvedDoc {
                id: adr.id.clone(),
                title: adr.title.clone(),
                source_ref,
                sha256,
                content,
            });
        }
        Ok((skills, adrs))
    }
}

fn resolve_source(
    source: &ContentSource,
    base_dir: Option<&Path>,
    strip_examples: bool,
) -> Result<(String, String)> {
    let (source_ref, raw) = match source {
        ContentSource::Inline { content } => ("inline".to_owned(), content.clone()),
        ContentSource::File { path } => {
            let dir = base_dir.ok_or("local file source is not permitted in a remote manifest")?;
            let full = dir.join(path);
            let text = read_bounded(&full, MAX_DOC_BYTES)?;
            (format!("file:{path}"), text)
        }
        ContentSource::Github {
            repo,
            revision,
            path,
        } => {
            let text = fetch_github_file(repo, revision, path)?;
            if text.len() > MAX_DOC_BYTES {
                return Err(format!(
                    "github:{repo}@{revision}:{path} exceeds {MAX_DOC_BYTES} bytes"
                ));
            }
            (format!("github:{repo}@{revision}:{path}"), text)
        }
    };
    let final_text = if strip_examples {
        strip_example_section(&raw)
    } else {
        raw
    };
    Ok((source_ref, final_text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_default_manifest_validates_and_inherits_defaults() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("review-team.json");
        let loaded = LoadedManifest::load(Some(path.to_str().unwrap())).unwrap();
        assert_eq!(loaded.manifest.name, "default-review-team");
        assert_eq!(loaded.manifest.effective_budget(None).unwrap(), 4.0);
        let agents = loaded.manifest.select_agents(&[]).unwrap();
        assert_eq!(agents.len(), 3);
        assert_eq!(agents[0].id, "correctness");
        assert_eq!(agents[0].model.as_deref(), Some("z-ai/glm-5.4"));
        assert_eq!(agents[0].timeout_seconds, 180);
        assert_eq!(agents[0].pass_score, 8);
        assert!(agents[0].blocking);
        assert!(agents[0].applicability_gate.is_none());
        assert_eq!(agents[1].id, "conciseness");
        assert_eq!(
            agents[1].model.as_deref(),
            Some("anthropic/claude-sonnet-5.5")
        );
        assert_eq!(agents[1].adrs.len(), 3);
        assert!(agents[1].applicability_gate.is_none());
        assert_eq!(agents[2].id, "snowflake-quality");
        assert_eq!(agents[2].model.as_deref(), Some("google/gemini-3.8-flash"));
        assert_eq!(agents[2].adrs.len(), 1);
        assert_eq!(agents[2].adrs[0].id, "SF-0001");
        let gate = agents[2].applicability_gate.as_ref().unwrap();
        assert_eq!(gate.model, "google/gemini-decision-1");
        assert_eq!(gate.timeout_seconds, 60);
    }

    #[test]
    fn validates_applicability_gate_defaults_and_bounds() {
        let valid = r#"{
            "schema_version": 1,
            "name": "gated-team",
            "description": "Gated",
            "agents": [{
                "id": "db",
                "title": "DB",
                "description": "desc",
                "model": "google/gemini-3.8-flash",
                "system_prompt": "p",
                "applicability_gate": { "prompt": "Does this PR touch SQL?" }
            }]
        }"#;
        let m: TeamManifest = serde_json::from_str(valid).unwrap();
        m.validate(true).unwrap();
        let resolved = m.select_agents(&[]).unwrap();
        let gate = resolved[0].applicability_gate.as_ref().unwrap();
        assert_eq!(gate.model, DEFAULT_GATE_MODEL);
        assert_eq!(gate.timeout_seconds, DEFAULT_GATE_TIMEOUT_SECONDS);

        let bad_timeout = r#"{
            "schema_version": 1,
            "name": "bad-gate",
            "description": "Bad",
            "agents": [{
                "id": "db",
                "title": "DB",
                "description": "desc",
                "system_prompt": "p",
                "applicability_gate": { "prompt": "SQL?", "timeout_seconds": 5 }
            }]
        }"#;
        let m_bad: TeamManifest = serde_json::from_str(bad_timeout).unwrap();
        assert!(m_bad.validate(true).is_err());
    }

    #[test]
    fn disabled_agent_skipped_by_default_but_selectable_explicitly() {
        let json = r#"{
            "schema_version": 1,
            "name": "sample-team",
            "description": "Sample",
            "defaults": { "model": "google/gemini-3.8-flash", "pass_score": 7, "timeout_seconds": 120 },
            "agents": [
                { "id": "alpha", "title": "A", "description": "desc", "system_prompt": "p" },
                { "id": "beta", "title": "B", "description": "desc", "enabled": false, "system_prompt": "p", "blocking": false }
            ]
        }"#;
        let m: TeamManifest = serde_json::from_str(json).unwrap();
        m.validate(true).unwrap();

        let default_active = m.select_agents(&[]).unwrap();
        assert_eq!(default_active.len(), 1);
        assert_eq!(default_active[0].id, "alpha");
        assert_eq!(
            default_active[0].model.as_deref(),
            Some("google/gemini-3.8-flash")
        );
        assert_eq!(default_active[0].pass_score, 7);
        assert_eq!(default_active[0].timeout_seconds, 120);

        let explicit = m.select_agents(&["beta".into()]).unwrap();
        assert_eq!(explicit.len(), 1);
        assert_eq!(explicit[0].id, "beta");
        assert!(!explicit[0].blocking);
    }

    #[test]
    fn rejects_remote_manifest_with_local_file_source() {
        let json = r#"{
            "schema_version": 1,
            "name": "remote-bad",
            "description": "Bad",
            "agents": [{
                "id": "a",
                "title": "A",
                "description": "desc",
                "system_prompt": "p",
                "skills": [{ "id": "s1", "source": { "kind": "file", "path": "local.md" } }]
            }]
        }"#;
        let m: TeamManifest = serde_json::from_str(json).unwrap();
        assert!(m.validate(true).is_ok());
        assert!(m.validate(false).is_err());
    }

    #[test]
    fn rejects_mutable_github_ref_in_manifest_and_adr() {
        assert!(parse_github_manifest_ref("github:acme/repo@main:review-team.json").is_err());
        let json = r#"{
            "schema_version": 1,
            "name": "bad",
            "description": "Bad",
            "agents": [{
                "id": "a",
                "title": "A",
                "description": "desc",
                "system_prompt": "p",
                "adrs": [{
                    "id": "0005",
                    "title": "ADR",
                    "source": { "kind": "github", "repo": "acme/repo", "revision": "main", "path": "adr/0005.md" }
                }]
            }]
        }"#;
        let m: TeamManifest = serde_json::from_str(json).unwrap();
        assert!(m.validate(true).is_err());
    }
}
