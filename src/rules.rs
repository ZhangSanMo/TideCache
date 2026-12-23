use anyhow::{Context, Result};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePolicy {
    Normal,
    Pin,
    NeverCache,
}

#[derive(Debug, Default, Clone)]
pub struct RuleEngine {
    pin_exts: Vec<String>,
    pin_prefixes: Vec<String>,
    never_cache_exts: Vec<String>,
    never_cache_prefixes: Vec<String>,
}

impl RuleEngine {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_toml_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read rules file {}", path.display()))?;
        Self::from_toml_str(&raw)
    }

    /// Lightweight zero-dependency parser for TideCache rules TOML:
    /// ```toml
    /// [pin]
    /// extensions = ["ini", "cfg", "sav"]
    /// paths = ["config/", "shaders/"]
    ///
    /// [never_cache]
    /// extensions = ["mkv", "mp4"]
    /// paths = ["videos/"]
    /// ```
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let mut engine = Self::default();
        let mut section = String::new();

        for raw_line in input.lines() {
            // Strip comments outside quotes
            let line = strip_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_lowercase();
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim().to_lowercase();
                let values = parse_string_array(v.trim());
                match (section.as_str(), key.as_str()) {
                    ("pin", "extensions") => {
                        engine.pin_exts.extend(
                            values
                                .into_iter()
                                .map(|s| s.trim_start_matches('.').to_lowercase())
                                .filter(|s| !s.is_empty()),
                        );
                    }
                    ("pin", "paths") => {
                        engine.pin_prefixes.extend(
                            values
                                .into_iter()
                                .map(|s| normalize_prefix(&s))
                                .filter(|s| !s.is_empty()),
                        );
                    }
                    ("never_cache", "extensions") => {
                        engine.never_cache_exts.extend(
                            values
                                .into_iter()
                                .map(|s| s.trim_start_matches('.').to_lowercase())
                                .filter(|s| !s.is_empty()),
                        );
                    }
                    ("never_cache", "paths") => {
                        engine.never_cache_prefixes.extend(
                            values
                                .into_iter()
                                .map(|s| normalize_prefix(&s))
                                .filter(|s| !s.is_empty()),
                        );
                    }
                    _ => {}
                }
            }
        }
        Ok(engine)
    }

    /// Evaluate policy for a relative path inside Sync Root.
    /// Precedence: Pin > NeverCache > Normal (fail-safe: never evict pinned files).
    pub fn evaluate(&self, rel_path: &str) -> CachePolicy {
        let norm = rel_path.replace('/', "\\").trim_start_matches('\\').to_lowercase();
        let ext = Path::new(&norm)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");

        if self.matches_list(&norm, ext, &self.pin_prefixes, &self.pin_exts) {
            return CachePolicy::Pin;
        }
        if self.matches_list(&norm, ext, &self.never_cache_prefixes, &self.never_cache_exts) {
            return CachePolicy::NeverCache;
        }
        CachePolicy::Normal
    }

    fn matches_list(&self, norm: &str, ext: &str, prefixes: &[String], exts: &[String]) -> bool {
        if !ext.is_empty() && exts.iter().any(|e| e == ext) {
            return true;
        }
        for p in prefixes {
            if norm == *p || norm.starts_with(p) {
                return true;
            }
        }
        false
    }
}

fn normalize_prefix(s: &str) -> String {
    s.replace('/', "\\")
        .trim()
        .trim_start_matches('\\')
        .to_lowercase()
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_string_array(val: &str) -> Vec<String> {
    let inner = val.trim().trim_start_matches('[').trim_end_matches(']');
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;

    for ch in inner.chars() {
        match ch {
            '"' | '\'' => {
                in_quotes = !in_quotes;
            }
            ',' if !in_quotes => {
                let s = cur.trim().to_string();
                if !s.is_empty() {
                    out.push(s);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let s = cur.trim().to_string();
    if !s.is_empty() {
        out.push(s);
    }
    out
}
