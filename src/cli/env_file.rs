//! `.env` file loading for CLI subcommands (matching `start.sh` lookup rules).
//!
//! Lookup order when no explicit `--env-file` is passed:
//!   1. `LIBRARIAN_ENV_FILE` environment variable (if set)
//!   2. `./.env` in the current directory
//!   3. `$XDG_CONFIG_HOME/librarian/.env` or `$HOME/.config/librarian/.env`
//!
//! Existing entries in the caller's environment are never overwritten.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Merge `.env` defaults into `env` without overwriting keys already present in `env`.
pub fn load_env_defaults(
    env: &mut HashMap<String, String>,
    explicit_path: Option<&Path>,
) -> Result<Option<PathBuf>> {
    let path = match explicit_path {
        Some(p) => {
            if !p.is_file() {
                anyhow::bail!("env file not found: {}", p.display());
            }
            p.to_path_buf()
        }
        None => match find_default_env_file(env) {
            Some(p) => p,
            None => return Ok(None),
        },
    };

    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read env file {}", path.display()))?;
    parse_env_into(&content, env);
    Ok(Some(path))
}

fn find_default_env_file(env: &HashMap<String, String>) -> Option<PathBuf> {
    if let Some(p) = env.get("LIBRARIAN_ENV_FILE").filter(|s| !s.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let local = PathBuf::from(".env");
    if local.is_file() {
        return Some(local);
    }
    if let Some(xdg) = env.get("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        let cand = PathBuf::from(xdg).join("librarian/.env");
        if cand.is_file() {
            return Some(cand);
        }
    }
    if let Some(home) = env.get("HOME").filter(|s| !s.is_empty()) {
        let cand = PathBuf::from(home).join(".config/librarian/.env");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn parse_env_into(content: &str, env: &mut HashMap<String, String>) {
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() {
            continue;
        }
        let val = unquote(raw_val.trim());
        env.entry(key.to_string()).or_insert(val);
    }
}

fn unquote(val: &str) -> String {
    if val.len() >= 2
        && ((val.starts_with('"') && val.ends_with('"'))
            || (val.starts_with('\'') && val.ends_with('\'')))
    {
        val[1..val.len() - 1].to_string()
    } else {
        val.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_env_without_clobbering_caller_values() {
        let mut env = HashMap::from([("CALIBRE_DIR".into(), "/caller/calibre".into())]);
        let content = "\
# comment
CALIBRE_DIR=/from/file
DATA_DIR=\"./my-data\"
export LIBRARIAN_URL='http://127.0.0.1:8085'
EMPTY=
";
        parse_env_into(content, &mut env);
        assert_eq!(env["CALIBRE_DIR"], "/caller/calibre");
        assert_eq!(env["DATA_DIR"], "./my-data");
        assert_eq!(env["LIBRARIAN_URL"], "http://127.0.0.1:8085");
        assert_eq!(env["EMPTY"], "");
    }
}
