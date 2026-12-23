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

    /// Lightweight zero-dependency parser for TideCache rules TOML (supports single-line
    /// and multi-line string arrays):
    /// ```toml
    /// [pin]
    /// extensions = ["ini", "cfg", "sav"]
    /// paths = [
    ///   "config/",
    ///   "shaders/",
    /// ]
    ///
    /// [never_cache]
    /// extensions = ["mkv", "mp4"]
    /// paths = ["videos/"]
    /// ```
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let mut engine = Self::default();
        let mut section = String::new();
        let mut pending_key: Option<String> = None;
        let mut pending_val = String::new();

        for raw_line in input.lines() {
            let line = strip_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }

            if let Some(key) = pending_key.take() {
                pending_val.push(' ');
                pending_val.push_str(line);
                if array_is_complete(&pending_val) {
                    apply_rule(&mut engine, &section, &key, &pending_val);
                    pending_val.clear();
                } else {
                    pending_key = Some(key);
                }
                continue;
            }

            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_lowercase();
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim().to_lowercase();
                let v_trim = v.trim();
                if v_trim.starts_with('[') && !array_is_complete(v_trim) {
                    pending_key = Some(key);
                    pending_val.clear();
                    pending_val.push_str(v_trim);
                } else {
                    apply_rule(&mut engine, &section, &key, v_trim);
                }
            }
        }

        if let Some(key) = pending_key.take() {
            apply_rule(&mut engine, &section, &key, &pending_val);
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
            let trimmed = p.trim_end_matches('\\');
            if trimmed.is_empty() {
                continue;
            }
            // Enforce path-segment boundary so "log" matches "log" or "log\a.txt",
            // never "login.dll" or "logo.png".
            if norm == trimmed {
                return true;
            }
            if norm.starts_with(trimmed) && norm.as_bytes().get(trimmed.len()) == Some(&b'\\') {
                return true;
            }
        }
        false
    }
}

fn apply_rule(engine: &mut RuleEngine, section: &str, key: &str, raw_val: &str) {
    let values = parse_string_array(raw_val);
    match (section, key) {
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

fn array_is_complete(s: &str) -> bool {
    let mut in_quotes = false;
    let mut quote_ch = '\0';
    let mut depth = 0i32;
    for ch in s.chars() {
        if in_quotes {
            if ch == quote_ch {
                in_quotes = false;
            }
        } else {
            match ch {
                '"' | '\'' => {
                    in_quotes = true;
                    quote_ch = ch;
                }
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            }
        }
    }
    depth <= 0
}

fn normalize_prefix(s: &str) -> String {
    s.replace('/', "\\")
        .trim()
        .trim_start_matches('\\')
        .to_lowercase()
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut quote_ch = '\0';
    for (idx, ch) in line.char_indices() {
        if in_quotes {
            if ch == quote_ch {
                in_quotes = false;
            }
        } else {
            match ch {
                '"' | '\'' => {
                    in_quotes = true;
                    quote_ch = ch;
                }
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

fn parse_string_array(val: &str) -> Vec<String> {
    let inner = val.trim().trim_start_matches('[').trim_end_matches(']');
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut quote_ch = '\0';

    for ch in inner.chars() {
        if in_quotes {
            if ch == quote_ch {
                in_quotes = false;
            } else {
                cur.push(ch);
            }
        } else {
            match ch {
                '"' | '\'' => {
                    in_quotes = true;
                    quote_ch = ch;
                }
                ',' => {
                    let s = cur.trim().to_string();
                    if !s.is_empty() {
                        out.push(s);
                    }
                    cur.clear();
                }
                _ => cur.push(ch),
            }
        }
    }
    let s = cur.trim().to_string();
    if !s.is_empty() {
        out.push(s);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_path_boundary_and_multiline_toml() {
        let toml = r#"
[pin]
extensions = [
  "ini",
  ".SAV", # inline comment
]
paths = [
  "config",
  "saves/",
]

[never_cache]
extensions = ["mkv", "mp4"]
paths = ["log", "videos/"]
"#;
        let engine = RuleEngine::from_toml_str(toml).unwrap();
        assert_eq!(engine.evaluate("config\\settings.dat"), CachePolicy::Pin);
        assert_eq!(engine.evaluate("config_backup\\a.dat"), CachePolicy::Normal);
        assert_eq!(engine.evaluate("saves\\slot1.bin"), CachePolicy::Pin);
        assert_eq!(engine.evaluate("game\\player.sav"), CachePolicy::Pin);
        assert_eq!(engine.evaluate("log\\app.txt"), CachePolicy::NeverCache);
        // Must NOT false-match prefix without segment boundary!
        assert_eq!(engine.evaluate("login.dll"), CachePolicy::Normal);
        assert_eq!(engine.evaluate("logo\\splash.png"), CachePolicy::Normal);
        // Pin overrides NeverCache
        assert_eq!(engine.evaluate("videos\\intro.ini"), CachePolicy::Pin);
        assert_eq!(engine.evaluate("videos\\intro.mkv"), CachePolicy::NeverCache);
    }
}
