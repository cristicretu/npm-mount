use std::collections::HashMap;
use std::path::Path;

/// Parsed `.npmrc` configuration (merged from `~/.npmrc` and `<project>/.npmrc`).
#[derive(Debug, Clone, Default)]
pub struct NpmrcConfig {
    /// Default registry URL (defaults to `https://registry.npmjs.org`).
    pub default_registry: Option<String>,
    /// Scoped registry overrides: `@scope` -> registry URL.
    pub scoped_registries: HashMap<String, String>,
    /// Auth bearer tokens keyed by normalized `//host/path/` prefix.
    pub auth_tokens: HashMap<String, String>,
}

impl NpmrcConfig {
    /// Load `~/.npmrc` (if present) overlaid with `<project_dir>/.npmrc` (if present).
    pub fn load_for_project(project_dir: &Path) -> Self {
        let mut cfg = Self::default();
        if let Some(home) = dirs::home_dir() {
            cfg.merge_file(&home.join(".npmrc"));
        }
        cfg.merge_file(&project_dir.join(".npmrc"));
        cfg
    }

    pub fn merge_file(&mut self, path: &Path) {
        if let Ok(content) = std::fs::read_to_string(path) {
            self.parse_str(&content);
        }
    }

    pub fn parse_str(&mut self, content: &str) {
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once('=') else {
                continue;
            };
            let key = raw_key.trim();
            let val = expand_env_vars(raw_val.trim().trim_matches('"').trim_matches('\''));
            if val.is_empty() {
                continue;
            }

            if key == "registry" {
                self.default_registry = Some(val.trim_end_matches('/').to_string());
            } else if let Some(scope) = key.strip_suffix(":registry")
                && scope.starts_with('@')
            {
                self.scoped_registries
                    .insert(scope.to_string(), val.trim_end_matches('/').to_string());
            } else if let Some(prefix) = key.strip_suffix(":_authToken") {
                let norm = normalize_auth_prefix(prefix);
                self.auth_tokens.insert(norm, val);
            }
        }
    }

    /// Resolve the registry URL for a package name (handling `@scope:registry` and `registry`).
    pub fn registry_for_package(&self, pkg_name: &str) -> &str {
        if pkg_name.starts_with('@')
            && let Some((scope, _)) = pkg_name.split_once('/')
            && let Some(reg) = self.scoped_registries.get(scope)
        {
            return reg.as_str();
        }
        self.default_registry
            .as_deref()
            .unwrap_or("https://registry.npmjs.org")
    }

    /// Find the longest-matching `_authToken` for a tarball download URL.
    pub fn auth_token_for_url(&self, url: &str) -> Option<&str> {
        let stripped = url
            .strip_prefix("https:")
            .or_else(|| url.strip_prefix("http:"))?;
        let mut best_len = 0usize;
        let mut best_tok: Option<&str> = None;
        for (prefix, tok) in &self.auth_tokens {
            if stripped.starts_with(prefix.as_str()) && prefix.len() > best_len {
                best_len = prefix.len();
                best_tok = Some(tok.as_str());
            }
        }
        best_tok
    }
}

fn normalize_auth_prefix(raw: &str) -> String {
    let s = raw.trim();
    let with_slashes = if s.starts_with("//") {
        s.to_string()
    } else {
        format!("//{s}")
    };
    if with_slashes.ends_with('/') {
        with_slashes
    } else {
        format!("{with_slashes}/")
    }
}

/// Expand `${ENV_VAR}` placeholders in `.npmrc` values (standard npm behavior).
fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let var_name = &after[..end];
            if let Ok(val) = std::env::var(var_name) {
                out.push_str(&val);
            }
            rest = &after[end + 1..];
        } else {
            out.push_str("${");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}
