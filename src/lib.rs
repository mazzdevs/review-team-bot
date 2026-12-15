pub mod cost;
pub mod evidence;
pub mod manifest;
pub mod model;
pub mod report;
pub mod worker;

use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub type Result<T> = std::result::Result<T, String>;
pub const MAX_BYTES: usize = 4 * 1024 * 1024;

pub fn private_dir(path: &Path) -> Result<()> {
    if path.exists() {
        return Err("output directory already exists; choose a fresh directory".into());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|_| "cannot create private output directory")?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| "cannot secure output directory".into())
}

pub fn ensure_private_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|_| "cannot create private directory")?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| "cannot secure private directory".into())
}

pub fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| format!("cannot create private artifact {}", path.display()))?;
    file.write_all(bytes)
        .map_err(|_| format!("cannot write artifact {}", path.display()))
}

pub fn save_json(path: &Path, value: &impl Serialize) -> Result<()> {
    save(
        path,
        &serde_json::to_vec_pretty(value).map_err(|_| "cannot serialize artifact")?,
    )
}

pub fn read_bounded(path: &Path, limit: usize) -> Result<String> {
    let file = fs::File::open(path).map_err(|_| format!("cannot open {}", path.display()))?;
    let mut data = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| format!("read failed for {}", path.display()))?;
    if data.len() > limit {
        return Err(format!("{} exceeds size limit", path.display()));
    }
    String::from_utf8(data).map_err(|_| format!("{} is not UTF-8", path.display()))
}

pub fn capture(command: &mut Command, input: Option<&[u8]>, limit: usize) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "could not start required executable")?;
    if let Some(bytes) = input {
        let result = child
            .stdin
            .take()
            .ok_or("child stdin unavailable")?
            .write_all(bytes);
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return Err("request input failed; no automatic retry".into());
        }
    }
    let mut bytes = Vec::new();
    let result = child
        .stdout
        .take()
        .ok_or("child stdout unavailable")?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes);
    if result.is_err() || bytes.len() > limit {
        let _ = child.kill();
        let _ = child.wait();
        return Err("response read failed or exceeded limit; no automatic retry".into());
    }
    let status = child.wait().map_err(|_| "could not wait for executable")?;
    if !status.success() {
        return Err(format!(
            "executable failed ({status}); no automatic retry; model billing, if applicable, may be unknown"
        ));
    }
    Ok(bytes)
}

pub fn gh(args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("timeout");
    cmd.args(["--kill-after=5s", "45s", "gh"])
        .args(args)
        .env("GH_PAGER", "cat")
        .env_remove("OPENROUTER_API_KEY");
    String::from_utf8(capture(&mut cmd, None, MAX_BYTES)?)
        .map_err(|_| "GitHub response is not UTF-8".into())
}

pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("timeout");
    cmd.args(["--kill-after=5s", "45s", "git", "-C"])
        .arg(dir)
        .args(args)
        .env("GIT_PAGER", "cat")
        .env_remove("OPENROUTER_API_KEY");
    String::from_utf8(capture(&mut cmd, None, MAX_BYTES)?)
        .map_err(|_| "git output is not UTF-8".into())
}

pub fn digest(text: &[u8]) -> Result<String> {
    let output = capture(&mut Command::new("sha256sum"), Some(text), 256)?;
    let hash = String::from_utf8(output)
        .map_err(|_| "invalid checksum output")?
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_owned();
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid checksum output".into());
    }
    Ok(hash)
}

pub fn credential_check(text: &str) -> Result<()> {
    for (name, value) in std::env::vars() {
        let name = name.to_ascii_uppercase();
        if value.len() >= 12
            && ["TOKEN", "API_KEY", "PRIVATE_KEY", "PASSWORD", "SECRET"]
                .iter()
                .any(|needle| name.contains(needle))
            && text.contains(&value)
        {
            return Err(
                "input contains a credential value from the environment; refusing disclosure"
                    .into(),
            );
        }
    }
    Ok(())
}

pub fn valid_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn strip_example_section(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.lines() {
        if line.trim().to_ascii_lowercase().starts_with("## example") {
            break;
        }
        lines.push(line);
    }
    lines.join("\n")
}

pub struct LockFile {
    path: PathBuf,
}

impl LockFile {
    pub fn acquire(state_dir: &Path) -> Result<Self> {
        ensure_private_dir(state_dir)?;
        let path = state_dir.join("active.lock");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|_| {
                format!(
                    "another review-team-bot run is active or did not clean up {}",
                    path.display()
                )
            })?;
        let payload = format!("pid={}\n", std::process::id());
        file.write_all(payload.as_bytes())
            .map_err(|_| "cannot write active.lock")?;
        Ok(Self { path })
    }

    pub fn release(self) -> Result<()> {
        fs::remove_file(&self.path).map_err(|_| "cannot remove active.lock".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_known_value() {
        assert_eq!(
            digest(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha_validation_rejects_mutable_refs() {
        assert!(valid_sha(&"a".repeat(40)));
        assert!(!valid_sha("main"));
        assert!(!valid_sha(&"z".repeat(40)));
    }

    #[test]
    fn strip_example_stops_at_example_heading() {
        let doc = "## Decision\nKeep it minimal.\n## Example\nSecret example";
        assert_eq!(strip_example_section(doc), "## Decision\nKeep it minimal.");
    }
}
