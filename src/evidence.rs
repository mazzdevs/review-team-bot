use crate::{credential_check, digest, gh, git, read_bounded, valid_sha, Result, MAX_BYTES};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrRef {
    pub repo: String,
    pub number: u64,
}

pub fn valid_repo(repo: &str) -> bool {
    let parts: Vec<_> = repo.split('/').collect();
    parts.len() == 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && *part != "."
                && *part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

pub fn parse_pr(text: &str) -> Result<PrRef> {
    let (repo, number) = if let Some(rest) = text.strip_prefix("https://github.com/") {
        let (repo, tail) = rest
            .split_once("/pull/")
            .ok_or("expected a GitHub pull request URL")?;
        let num = tail.split('/').next().unwrap_or("");
        (repo, num)
    } else {
        text.split_once('#').ok_or("expected owner/repo#number")?
    };
    if !valid_repo(repo) || number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid PR reference".into());
    }
    let number: u64 = number.parse().map_err(|_| "invalid PR number")?;
    if number == 0 {
        return Err("PR number must be positive".into());
    }
    Ok(PrRef {
        repo: repo.into(),
        number,
    })
}

pub fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.starts_with('/')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".." && p != ".git")
        && !path.rsplit('/').next().unwrap_or("").starts_with(".env")
        && ![".pem", ".p8", ".key", ".der", ".p12"]
            .iter()
            .any(|s| path.to_ascii_lowercase().ends_with(s))
}

fn encoded_path(path: &str) -> String {
    path.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

pub fn fetch_github_file(repo: &str, revision: &str, path: &str) -> Result<String> {
    if !valid_repo(repo) || !valid_sha(revision) || !safe_path(path) {
        return Err("invalid pinned GitHub source reference".into());
    }
    let url = format!(
        "repos/{repo}/contents/{}?ref={revision}",
        encoded_path(path)
    );
    let text = gh(&["api", &url, "-H", "Accept: application/vnd.github.raw+json"])?;
    if text.contains('\0') {
        return Err("binary source is unsupported; refusing incomplete review".into());
    }
    credential_check(&text)?;
    Ok(text)
}

fn api(path: &str) -> Result<Value> {
    serde_json::from_str(&gh(&["api", path])?).map_err(|_| "invalid GitHub JSON".into())
}

fn text<'a>(value: &'a Value, pointer: &str) -> Result<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("GitHub metadata missing {pointer}"))
}

fn count(value: &Value, field: &str) -> Result<usize> {
    value[field]
        .as_u64()
        .and_then(|x| usize::try_from(x).ok())
        .ok_or_else(|| format!("GitHub metadata missing {field}"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Source {
    pub id: String,
    pub kind: String,
    pub repo: String,
    pub revision: String,
    pub path: String,
    pub sha256: String,
    pub content: String,
}

impl Source {
    pub fn new(
        kind: &str,
        repo: &str,
        revision: &str,
        path: &str,
        content: String,
    ) -> Result<Self> {
        credential_check(&content)?;
        Ok(Self {
            id: format!("{kind}:{repo}@{revision}:{path}"),
            kind: kind.into(),
            repo: repo.into(),
            revision: revision.into(),
            path: path.into(),
            sha256: digest(content.as_bytes())?,
            content,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrSnapshot {
    pub reference: PrRef,
    pub title: String,
    pub head: String,
    pub base: String,
    pub base_branch_head: String,
    pub changed_files: usize,
    pub changed_lines: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evidence {
    pub prs: Vec<PrSnapshot>,
    pub sources: Vec<Source>,
    pub limitations: Vec<String>,
}

fn read_local_file(dir: &Path, path: &str) -> Result<String> {
    if !safe_path(path) {
        return Err("unsafe or potentially secret local file path".into());
    }
    let full = dir.join(path);
    let text = read_bounded(&full, MAX_BYTES / 2)?;
    if text.contains('\0') {
        return Err("binary source is unsupported; refusing incomplete review".into());
    }
    credential_check(&text)?;
    Ok(text)
}

fn untracked_diff_block(path: &str, content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let count = lines.len();
    let mut out = format!(
        "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n"
    );
    if count > 0 {
        out.push_str(&format!("@@ -0,0 +1,{count} @@\n"));
        for line in lines {
            out.push('+');
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

pub fn parse_local_dir(value: &str) -> Result<(Option<String>, PathBuf)> {
    let (scope, raw_path) = match value.split_once('=') {
        Some((scope, path)) if valid_repo(scope) => (Some(scope.to_owned()), path),
        _ => (None, value),
    };
    if raw_path.is_empty() {
        return Err("local directory path must not be empty".into());
    }
    Ok((scope, PathBuf::from(raw_path)))
}

impl Evidence {
    pub fn snapshot_with_local(
        refs: &[PrRef],
        contexts: &[String],
        local_dirs: &[(Option<String>, PathBuf)],
    ) -> Result<Self> {
        if refs.is_empty() {
            return Err("at least one --pr is required".into());
        }
        for (scope, dir) in local_dirs {
            if let Some(repo) = scope {
                if !valid_repo(repo) || !refs.iter().any(|r| r.repo.eq_ignore_ascii_case(repo)) {
                    return Err("local-dir scope must name a selected PR repository".into());
                }
            } else if refs.len() > 1 {
                return Err(
                    "unscoped --local-dir is only allowed with a single PR; use OWNER/REPO=PATH"
                        .into(),
                );
            }
            if !dir.is_dir() {
                return Err("local directory does not exist".into());
            }
        }
        let contexts = contexts
            .iter()
            .map(|value| {
                let (scope, path) = match value.split_once("::") {
                    Some((scope, path)) => {
                        if !valid_repo(scope)
                            || !refs.iter().any(|r| r.repo.eq_ignore_ascii_case(scope))
                        {
                            return Err(
                                "context scope must name a selected PR repository".to_string()
                            );
                        }
                        (Some(scope), path)
                    }
                    None => (None, value.as_str()),
                };
                if !safe_path(path) {
                    return Err("unsafe explicit context path".to_string());
                }
                Ok((scope, path))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut result = Self {
            prs: Vec::new(),
            sources: Vec::new(),
            limitations: vec![
                "No tests or reviewed code were executed; review is static source inspection only."
                    .into(),
                "Only PR diffs, changed files, and explicitly requested context paths were fetched."
                    .into(),
            ],
        };
        for reference in refs {
            let endpoint = format!("repos/{}/pulls/{}", reference.repo, reference.number);
            let meta = api(&endpoint)?;
            let head = text(&meta, "/head/sha")?.to_owned();
            let base_branch_head = text(&meta, "/base/sha")?.to_owned();
            if !valid_sha(&head) || !valid_sha(&base_branch_head) {
                return Err("GitHub returned invalid commit SHA".into());
            }
            let comparison = api(&format!(
                "repos/{}/compare/{base_branch_head}...{head}",
                reference.repo
            ))?;
            let base = text(&comparison, "/merge_base_commit/sha")?.to_owned();
            if !valid_sha(&base) {
                return Err("GitHub returned invalid merge-base SHA".into());
            }
            let local_dir = local_dirs
                .iter()
                .find(|(scope, _)| {
                    scope
                        .as_deref()
                        .is_none_or(|repo| repo.eq_ignore_ascii_case(&reference.repo))
                })
                .map(|(_, dir)| dir.as_path());
            if let Some(dir) = local_dir {
                result.collect_local(
                    reference,
                    &meta,
                    &head,
                    &base,
                    &base_branch_head,
                    dir,
                    &contexts,
                )?;
            } else {
                result.collect_remote(
                    reference,
                    &endpoint,
                    &meta,
                    &head,
                    &base,
                    &base_branch_head,
                    &contexts,
                )?;
            }
        }
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_local(
        &mut self,
        reference: &PrRef,
        meta: &Value,
        head: &str,
        base: &str,
        base_branch_head: &str,
        dir: &Path,
        contexts: &[(Option<&str>, &str)],
    ) -> Result<()> {
        let local_head = git(dir, &["rev-parse", "--verify", "HEAD"])?;
        if local_head.trim() != head {
            return Err("local directory HEAD does not match PR head SHA".into());
        }
        git(dir, &["cat-file", "-e", &format!("{base}^{{commit}}")])?;
        let dirty_tracked: HashSet<String> = git(dir, &["diff", "--name-only", "HEAD"])?
            .lines()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let name_status = git(dir, &["diff", "--name-status", base])?;
        let untracked: Vec<String> = git(dir, &["ls-files", "--others", "--exclude-standard"])?
            .lines()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let tracked_entries: Vec<&str> = name_status
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect();
        let total = tracked_entries.len() + untracked.len();
        if total == 0 || total > 200 {
            return Err("local PR overlay must have 1–200 changed files".into());
        }
        let mut diff = git(dir, &["diff", base])?;
        for path in &untracked {
            let content = read_local_file(dir, path)?;
            if !diff.is_empty() && !diff.ends_with('\n') {
                diff.push('\n');
            }
            diff.push_str(&untracked_diff_block(path, &content));
        }
        let changed_lines = diff
            .lines()
            .filter(|l| {
                (l.starts_with('+') && !l.starts_with("+++ "))
                    || (l.starts_with('-') && !l.starts_with("--- "))
            })
            .count();
        let diff_rev = if dirty_tracked.is_empty() && untracked.is_empty() {
            head
        } else {
            "local-working-tree"
        };
        self.sources.push(Source::new(
            "diff",
            &reference.repo,
            diff_rev,
            "PR.diff",
            diff,
        )?);
        self.sources.push(Source::new(
            "author_claim",
            &reference.repo,
            head,
            "PR-description.md",
            meta["body"].as_str().unwrap_or("").into(),
        )?);
        for line in tracked_entries {
            let parts: Vec<&str> = line.split('\t').collect();
            let status = parts.first().copied().unwrap_or("");
            let (old_path, new_path) = if status.starts_with('R') || status.starts_with('C') {
                if parts.len() < 3 {
                    return Err("invalid git rename status line".into());
                }
                (parts[1], parts[2])
            } else {
                if parts.len() < 2 {
                    return Err("invalid git diff status line".into());
                }
                (parts[1], parts[1])
            };
            if !safe_path(new_path) || !safe_path(old_path) {
                return Err("unsafe or potentially secret changed-file path".into());
            }
            if status != "D" {
                let rev = if dirty_tracked.contains(new_path) {
                    "local-working-tree"
                } else {
                    head
                };
                let content = read_local_file(dir, new_path)?;
                self.push_unique("head_source", &reference.repo, rev, new_path, content)?;
            }
            self.check_size()?;
        }
        for path in &untracked {
            let content = read_local_file(dir, path)?;
            self.push_unique(
                "head_source",
                &reference.repo,
                "local-working-tree",
                path,
                content,
            )?;
            self.check_size()?;
        }
        for (scope, path) in contexts {
            if scope.is_none_or(|repo| repo.eq_ignore_ascii_case(&reference.repo)) {
                let rev = if dirty_tracked.contains(*path) || untracked.iter().any(|u| u == path) {
                    "local-working-tree"
                } else {
                    head
                };
                let content = read_local_file(dir, path)?;
                self.push_unique("context_source", &reference.repo, rev, path, content)?;
                self.check_size()?;
            }
        }
        self.limitations.push(format!(
            "Local working-tree overlay applied for {} on top of commit {}.",
            reference.repo, head
        ));
        self.prs.push(PrSnapshot {
            reference: reference.clone(),
            title: text(meta, "/title")?.into(),
            head: head.into(),
            base: base.into(),
            base_branch_head: base_branch_head.into(),
            changed_files: total,
            changed_lines,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_remote(
        &mut self,
        reference: &PrRef,
        endpoint: &str,
        meta: &Value,
        head: &str,
        base: &str,
        base_branch_head: &str,
        contexts: &[(Option<&str>, &str)],
    ) -> Result<()> {
        let total = count(meta, "changed_files")?;
        if total == 0 || total > 200 {
            return Err("PR must have 1–200 changed files; split or narrow large PRs".into());
        }
        let mut files = Vec::new();
        for page in 1..=total.div_ceil(100) {
            let batch = api(&format!("{endpoint}/files?per_page=100&page={page}"))?;
            files.extend(
                batch
                    .as_array()
                    .ok_or("invalid PR file list")?
                    .iter()
                    .cloned(),
            );
        }
        if files.len() != total {
            return Err("incomplete PR file list".into());
        }
        let changed_lines = count(meta, "additions")? + count(meta, "deletions")?;
        let diff = gh(&[
            "api",
            endpoint,
            "-H",
            "Accept: application/vnd.github.v3.diff",
        ])?;
        if diff.contains('\0') {
            return Err("binary PR diff is unsupported".into());
        }
        self.sources
            .push(Source::new("diff", &reference.repo, head, "PR.diff", diff)?);
        self.sources.push(Source::new(
            "author_claim",
            &reference.repo,
            head,
            "PR-description.md",
            meta["body"].as_str().unwrap_or("").into(),
        )?);
        for item in &files {
            let path = text(item, "/filename")?;
            let status = text(item, "/status")?;
            if !safe_path(path) {
                return Err("unsafe or potentially secret changed-file path".into());
            }
            if status != "removed" {
                let content = fetch_github_file(&reference.repo, head, path)?;
                self.push_unique("head_source", &reference.repo, head, path, content)?;
            }
            self.check_size()?;
        }
        for (scope, path) in contexts {
            if scope.is_none_or(|repo| repo.eq_ignore_ascii_case(&reference.repo)) {
                let content = fetch_github_file(&reference.repo, head, path)?;
                self.push_unique("context_source", &reference.repo, head, path, content)?;
                self.check_size()?;
            }
        }
        self.prs.push(PrSnapshot {
            reference: reference.clone(),
            title: text(meta, "/title")?.into(),
            head: head.into(),
            base: base.into(),
            base_branch_head: base_branch_head.into(),
            changed_files: total,
            changed_lines,
        });
        Ok(())
    }

    fn push_unique(
        &mut self,
        kind: &str,
        repo: &str,
        revision: &str,
        path: &str,
        content: String,
    ) -> Result<()> {
        let id = format!("{kind}:{repo}@{revision}:{path}");
        if !self.sources.iter().any(|s| s.id == id) {
            self.sources
                .push(Source::new(kind, repo, revision, path, content)?);
        }
        Ok(())
    }

    fn check_size(&self) -> Result<()> {
        let bytes: usize = self.sources.iter().map(|s| s.content.len()).sum();
        if bytes > MAX_BYTES {
            return Err("PR evidence exceeds 4 MiB safety limit".into());
        }
        Ok(())
    }

    /// Renders a deterministic, budget-bounded packet prioritizing PR descriptions, diffs,
    /// context files, and head sources without silently dropping the diff.
    pub fn render_packet(&self, max_bytes: usize) -> Result<String> {
        let mut out = String::from("# Pull Request Evidence Packet\n\n## Pull Requests\n");
        for pr in &self.prs {
            out.push_str(&format!(
                "- {}#{} \"{}\" (head {}, base {}, {} files, {} changed lines)\n",
                pr.reference.repo,
                pr.reference.number,
                pr.title,
                &pr.head[..pr.head.len().min(12)],
                &pr.base[..pr.base.len().min(12)],
                pr.changed_files,
                pr.changed_lines
            ));
        }
        let order = ["author_claim", "diff", "context_source", "head_source"];
        let mut omitted_sources = Vec::new();
        for kind in order {
            for src in self.sources.iter().filter(|s| s.kind == kind) {
                let block = format!(
                    "\n## [source:{}] ({})\n```\n{}\n```\n",
                    src.id, src.path, src.content
                );
                if out.len() + block.len() <= max_bytes {
                    out.push_str(&block);
                } else if kind == "diff" {
                    return Err(format!(
                        "PR diff ({} bytes) exceeds compact prompt budget ({max_bytes} bytes); split the PR",
                        src.content.len()
                    ));
                } else {
                    omitted_sources.push(src.id.clone());
                }
            }
        }
        if !omitted_sources.is_empty() {
            out.push_str("\n## Omitted Full Head Sources (Diff Included Above)\n");
            for id in omitted_sources {
                if out.len() + id.len() + 4 <= max_bytes {
                    out.push_str(&format!("- {id}\n"));
                }
            }
        }
        Ok(out)
    }

    /// Renders a compact, deterministic PR summary (metadata, every changed file path,
    /// bounded PR descriptions, and a bounded diff excerpt) for lightweight applicability gates.
    pub fn render_gate_summary(&self, max_bytes: usize) -> String {
        let mut out = String::from("# Pull Request Applicability Summary\n\n## Pull Requests\n");
        for pr in &self.prs {
            out.push_str(&format!(
                "- {}#{} \"{}\" ({} files, {} changed lines)\n",
                pr.reference.repo,
                pr.reference.number,
                pr.title,
                pr.changed_files,
                pr.changed_lines
            ));
        }

        let mut seen = HashSet::new();
        let mut changed_files = Vec::new();
        for src in &self.sources {
            if src.kind == "diff" {
                for line in src.content.lines() {
                    if let Some(rest) = line.strip_prefix("diff --git a/") {
                        if let Some((_, b_path)) = rest.split_once(" b/") {
                            let entry = format!("{} :: {b_path}", src.repo);
                            if seen.insert(entry.clone()) {
                                changed_files.push(entry);
                            }
                        }
                    }
                }
            } else if matches!(src.kind.as_str(), "head_source" | "context_source") {
                let entry = format!("{} :: {}", src.repo, src.path);
                if seen.insert(entry.clone()) {
                    changed_files.push(entry);
                }
            }
        }
        if !changed_files.is_empty() {
            out.push_str("\n## Changed Files\n");
            for entry in changed_files {
                let line = format!("- {entry}\n");
                if out.len() + line.len() <= max_bytes {
                    out.push_str(&line);
                }
            }
        }

        for src in self.sources.iter().filter(|s| s.kind == "author_claim") {
            let trimmed = src.content.trim();
            if trimmed.is_empty() {
                continue;
            }
            let excerpt = truncate_utf8(trimmed, 4096);
            let block = format!("\n## PR Description ({})\n{}\n", src.repo, excerpt);
            if out.len() + block.len() <= max_bytes {
                out.push_str(&block);
            }
        }

        for src in self.sources.iter().filter(|s| s.kind == "diff") {
            let header = format!("\n## Diff Excerpt ({})\n```\n", src.repo);
            let footer = "\n```\n";
            if out.len() + header.len() + footer.len() + 64 >= max_bytes {
                break;
            }
            let remaining = max_bytes - out.len() - header.len() - footer.len();
            let excerpt = truncate_utf8(&src.content, remaining);
            out.push_str(&header);
            out.push_str(&excerpt);
            out.push_str(footer);
        }

        out
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let marker = "\n... [truncated]";
    if max_bytes <= marker.len() {
        return String::new();
    }
    let mut end = max_bytes - marker.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &text[..end], marker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pr_refs_and_urls() {
        assert_eq!(
            parse_pr("owner/repo#42").unwrap(),
            PrRef {
                repo: "owner/repo".into(),
                number: 42
            }
        );
        assert_eq!(
            parse_pr("https://github.com/owner/repo/pull/5069/changes").unwrap(),
            PrRef {
                repo: "owner/repo".into(),
                number: 5069
            }
        );
        assert!(parse_pr("owner/repo#0").is_err());
        assert!(parse_pr("bad").is_err());
    }

    #[test]
    fn blocks_secret_and_traversal_paths() {
        assert!(safe_path("src/app.tsx"));
        assert!(!safe_path("../secret.txt"));
        assert!(!safe_path(".env.local"));
        assert!(!safe_path("keys/prod.pem"));
        assert!(!safe_path(".git/config"));
    }
}
