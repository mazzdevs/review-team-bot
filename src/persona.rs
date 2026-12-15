use crate::evidence::{fetch_github_file, safe_path, valid_repo};
use crate::model::model_name;
use crate::{credential_check, digest, read_bounded, strip_example_section, valid_sha, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_DOC_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PersonaApi {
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

fn default_max_output_tokens() -> usize {
    4000
}
fn default_pass_score() -> u8 {
    8
}
fn default_blocking() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaConfig {
    pub schema_version: u8,
    pub name: String,
    pub title: String,
    pub description: String,
    #[serde(default)]
    pub api: PersonaApi,
    #[serde(default)]
    pub preferred_model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default = "default_max_output_tokens")]
    pub max_output_tokens: usize,
    #[serde(default = "default_pass_score")]
    pub pass_score: u8,
    #[serde(default = "default_blocking")]
    pub blocking: bool,
    pub system_prompt: String,
    #[serde(default)]
    pub focus: Vec<String>,
    #[serde(default)]
    pub skills: Vec<SkillSpec>,
    #[serde(default)]
    pub adrs: Vec<AdrSpec>,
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
pub struct PersonaBundle {
    pub config: PersonaConfig,
    pub effective_model: String,
    pub skills: Vec<ResolvedDoc>,
    pub adrs: Vec<ResolvedDoc>,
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

fn validate_source(source: &ContentSource) -> Result<()> {
    match source {
        ContentSource::Inline { content } => {
            if content.trim().is_empty() || content.len() > MAX_DOC_BYTES {
                return Err("inline skill/ADR content must be non-empty and <= 64 KiB".into());
            }
        }
        ContentSource::File { path } => {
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

impl PersonaConfig {
    pub fn load(path: &Path) -> Result<(Self, PathBuf)> {
        let text = read_bounded(path, 128 * 1024)?;
        let config: Self = serde_json::from_str(&text)
            .map_err(|e| format!("invalid persona JSON {}: {e}", path.display()))?;
        config.validate()?;
        let base_dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Ok((config, base_dir))
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != 1 {
            return Err("persona schema_version must be 1".into());
        }
        if !valid_slug(&self.name) {
            return Err(format!(
                "persona name '{}' must be lowercase ASCII slug ([a-z][a-z0-9_-]*)",
                self.name
            ));
        }
        if self.title.trim().is_empty()
            || self.description.trim().is_empty()
            || self.system_prompt.trim().is_empty()
        {
            return Err(format!(
                "persona '{}' must have non-empty title, description, and system_prompt",
                self.name
            ));
        }
        if let Some(model) = &self.preferred_model {
            if !model_name(model) {
                return Err(format!(
                    "persona '{}' has invalid preferred_model '{model}'",
                    self.name
                ));
            }
        }
        if let Some(effort) = &self.reasoning_effort {
            if !["none", "minimal", "low", "medium", "high"].contains(&effort.as_str()) {
                return Err(format!(
                    "persona '{}' has invalid reasoning_effort '{effort}'",
                    self.name
                ));
            }
        }
        if !(256..=16000).contains(&self.max_output_tokens) {
            return Err(format!(
                "persona '{}' max_output_tokens must be in 256..=16000",
                self.name
            ));
        }
        if !(1..=10).contains(&self.pass_score) {
            return Err(format!(
                "persona '{}' pass_score must be in 1..=10",
                self.name
            ));
        }
        if self.focus.len() > 24 || self.skills.len() > 16 || self.adrs.len() > 32 {
            return Err(format!(
                "persona '{}' exceeds focus/skills/adrs count limits",
                self.name
            ));
        }
        let mut skill_ids = HashSet::new();
        for skill in &self.skills {
            if skill.id.trim().is_empty() || !skill_ids.insert(skill.id.as_str()) {
                return Err(format!(
                    "persona '{}' has empty or duplicate skill id '{}'",
                    self.name, skill.id
                ));
            }
            validate_source(&skill.source)?;
        }
        let mut adr_ids = HashSet::new();
        for adr in &self.adrs {
            if adr.id.trim().is_empty()
                || adr.title.trim().is_empty()
                || !adr_ids.insert(adr.id.as_str())
            {
                return Err(format!(
                    "persona '{}' has empty or duplicate ADR id '{}'",
                    self.name, adr.id
                ));
            }
            validate_source(&adr.source)?;
        }
        Ok(())
    }

    pub fn resolve_model(
        &self,
        global_override: Option<&str>,
        per_persona_overrides: &HashMap<String, String>,
    ) -> Result<String> {
        let env_model = std::env::var("REVIEW_TEAM_MODEL").ok();
        let pi_model = (std::env::var("PI_PROVIDER").as_deref() == Ok("openrouter"))
            .then(|| std::env::var("PI_MODEL").ok())
            .flatten();
        let chosen = per_persona_overrides
            .get(&self.name)
            .cloned()
            .or_else(|| global_override.map(str::to_owned))
            .or_else(|| self.preferred_model.clone())
            .or(env_model)
            .or(pi_model)
            .ok_or_else(|| {
                format!(
                    "persona '{}' has no preferred_model; pass --model or set REVIEW_TEAM_MODEL",
                    self.name
                )
            })?;
        if !model_name(&chosen) {
            return Err(format!(
                "invalid model ID '{chosen}' for persona '{}'",
                self.name
            ));
        }
        Ok(chosen)
    }

    pub fn resolve_docs(&self, base_dir: &Path) -> Result<(Vec<ResolvedDoc>, Vec<ResolvedDoc>)> {
        let mut skills = Vec::with_capacity(self.skills.len());
        for skill in &self.skills {
            let (source_ref, content) = resolve_content(&skill.source, base_dir)?;
            skills.push(ResolvedDoc {
                id: skill.id.clone(),
                title: skill.id.clone(),
                source_ref,
                sha256: digest(content.as_bytes())?,
                content,
            });
        }
        let mut adrs = Vec::with_capacity(self.adrs.len());
        for adr in &self.adrs {
            let (source_ref, raw) = resolve_content(&adr.source, base_dir)?;
            let content = if adr.strip_examples {
                strip_example_section(&raw)
            } else {
                raw
            };
            adrs.push(ResolvedDoc {
                id: adr.id.clone(),
                title: adr.title.clone(),
                source_ref,
                sha256: digest(content.as_bytes())?,
                content,
            });
        }
        Ok((skills, adrs))
    }
}

fn resolve_content(source: &ContentSource, base_dir: &Path) -> Result<(String, String)> {
    match source {
        ContentSource::Inline { content } => {
            credential_check(content)?;
            Ok(("inline".into(), content.clone()))
        }
        ContentSource::File { path } => {
            let full = base_dir.join(path);
            let content = read_bounded(&full, MAX_DOC_BYTES)?;
            credential_check(&content)?;
            Ok((format!("file:{path}"), content))
        }
        ContentSource::Github {
            repo,
            revision,
            path,
        } => {
            let content = fetch_github_file(repo, revision, path)?;
            if content.len() > MAX_DOC_BYTES {
                return Err(format!(
                    "GitHub doc {repo}@{revision}:{path} exceeds 64 KiB"
                ));
            }
            Ok((format!("github:{repo}@{revision}:{path}"), content))
        }
    }
}

pub fn default_personas_dir() -> PathBuf {
    let cwd_dir = PathBuf::from("personas");
    if cwd_dir.is_dir() {
        return cwd_dir;
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(4) {
            let candidate = ancestor.join("personas");
            if candidate.is_dir() {
                return candidate;
            }
        }
    }
    cwd_dir
}

pub fn load_selected_personas(
    specs: &[String],
    personas_dir: &Path,
) -> Result<Vec<(PersonaConfig, PathBuf)>> {
    let mut loaded = Vec::new();
    let mut seen = HashSet::new();
    if specs.is_empty() {
        if !personas_dir.is_dir() {
            return Err(format!(
                "personas directory '{}' does not exist; pass --personas-dir or --persona <path>",
                personas_dir.display()
            ));
        }
        let mut paths: Vec<PathBuf> = fs::read_dir(personas_dir)
            .map_err(|_| format!("cannot list personas directory {}", personas_dir.display()))?
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        paths.sort();
        if paths.is_empty() {
            return Err(format!(
                "no persona .json files found in {}",
                personas_dir.display()
            ));
        }
        for path in paths {
            let (cfg, base) = PersonaConfig::load(&path)?;
            if !seen.insert(cfg.name.clone()) {
                return Err(format!("duplicate persona name '{}'", cfg.name));
            }
            loaded.push((cfg, base));
        }
    } else {
        for spec in specs {
            let path = if spec.contains('/') || spec.ends_with(".json") {
                PathBuf::from(spec)
            } else {
                personas_dir.join(format!("{spec}.json"))
            };
            let (cfg, base) = PersonaConfig::load(&path)?;
            if !seen.insert(cfg.name.clone()) {
                return Err(format!("duplicate persona '{}'", cfg.name));
            }
            loaded.push((cfg, base));
        }
    }
    Ok(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_default_personas_validate_cleanly() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("personas");
        let loaded = load_selected_personas(&[], &dir).unwrap();
        let names: Vec<&str> = loaded.iter().map(|(c, _)| c.name.as_str()).collect();
        assert_eq!(names, vec!["conciseness", "correctness"]);
        let conciseness = &loaded[0].0;
        let adr_ids: Vec<&str> = conciseness.adrs.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(adr_ids, vec!["0003", "0004", "0005"]);
    }

    #[test]
    fn rejects_mutable_github_ref_in_adr() {
        let bad = serde_json::json!({
            "schema_version": 1,
            "name": "bad",
            "title": "Bad",
            "description": "desc",
            "system_prompt": "prompt",
            "adrs": [{
                "id": "0001",
                "title": "Rule",
                "source": {
                    "kind": "github",
                    "repo": "mazzdevs/mazzdevs-swe-preferences",
                    "revision": "main",
                    "path": "adr/0003.md"
                }
            }]
        });
        let cfg: PersonaConfig = serde_json::from_value(bad).unwrap();
        assert!(cfg.validate().is_err());
    }
}
