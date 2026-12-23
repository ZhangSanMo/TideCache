use anyhow::{Context, Result};
use std::fs;
use std::path::Path;
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePolicy {
    Normal,
    Pin,
    NeverCache,
}

/// Thread-safe, hot-reloadable wrapper around an immutable `RuleEngine` snapshot.
/// Reads only clone an `Arc` pointer (nanoseconds, zero disk I/O).
#[derive(Debug, Default)]
pub struct SharedRules {
    inner: RwLock<Arc<RuleEngine>>,
}

impl SharedRules {
    pub fn new(engine: RuleEngine) -> Self {
        Self {
            inner: RwLock::new(Arc::new(engine)),
        }
    }

    pub fn snapshot(&self) -> Arc<RuleEngine> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn replace(&self, engine: RuleEngine) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        *guard = Arc::new(engine);
    }

    pub fn evaluate(&self, rel_path: &str) -> CachePolicy {
        self.snapshot().evaluate(rel_path)
    }

    pub fn summary(&self) -> crate::ipc::RulesSummary {
        self.snapshot().summary()
    }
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

    pub fn summary(&self) -> crate::ipc::RulesSummary {
        crate::ipc::RulesSummary {
            pin_extensions: self.pin_exts.clone(),
            pin_paths: self.pin_prefixes.clone(),
            never_cache_extensions: self.never_cache_exts.clone(),
            never_cache_paths: self.never_cache_prefixes.clone(),
        }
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
            if trimmed.contains('*') || trimmed.contains('?') {
                if glob_match(trimmed, norm) {
                    return true;
                }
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

/// Exact, zero-dependency glob matcher for normalized lowercase Windows relative paths (`\` separator).
/// - `**\` matches zero or more directory levels (e.g. `games\**\*.pak` matches both `games\a.pak` and `games\x\y\a.pak`).
/// - `**` matches zero or more characters including `\`.
/// - `*` matches zero or more characters except `\` (single path segment).
/// - `?` matches any single character except `\`.
fn glob_match(pattern: &str, text: &str) -> bool {
    #[derive(Clone, Copy)]
    enum Tok {
        Lit(char),
        AnyNonSep,
        Star,
        GlobStar,     // `**`
        GlobStarSep,  // `**\`
    }

    let mut toks = Vec::new();
    let p: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < p.len() {
        if p[i] == '*' {
            if i + 1 < p.len() && p[i + 1] == '*' {
                while i + 1 < p.len() && p[i + 1] == '*' {
                    i += 1;
                }
                i += 1;
                if i < p.len() && p[i] == '\\' {
                    toks.push(Tok::GlobStarSep);
                    i += 1;
                } else {
                    toks.push(Tok::GlobStar);
                }
            } else {
                toks.push(Tok::Star);
                i += 1;
            }
        } else if p[i] == '?' {
            toks.push(Tok::AnyNonSep);
            i += 1;
        } else {
            toks.push(Tok::Lit(p[i]));
            i += 1;
        }
    }

    let t: Vec<char> = text.chars().collect();
    let n = t.len();
    let mut prev = vec![false; n + 1];
    let mut curr = vec![false; n + 1];
    prev[0] = true;

    for tok in toks {
        curr.fill(false);
        match tok {
            Tok::Lit(c) => {
                for j in 0..n {
                    if prev[j] && t[j] == c {
                        curr[j + 1] = true;
                    }
                }
            }
            Tok::AnyNonSep => {
                for j in 0..n {
                    if prev[j] && t[j] != '\\' {
                        curr[j + 1] = true;
                    }
                }
            }
            Tok::Star => {
                curr[0] = prev[0];
                for j in 0..n {
                    curr[j + 1] = prev[j + 1] || (curr[j] && t[j] != '\\');
                }
            }
            Tok::GlobStar => {
                let mut seen = false;
                for j in 0..=n {
                    if prev[j] {
                        seen = true;
                    }
                    curr[j] = seen;
                }
            }
            Tok::GlobStarSep => {
                // Match zero directory segments (prev[j]) or end right after any `\` preceded by a match.
                let mut seen = false;
                for j in 0..=n {
                    if prev[j] {
                        curr[j] = true;
                        seen = true;
                    }
                    if seen && j > 0 && t[j - 1] == '\\' {
                        curr[j] = true;
                    }
                }
            }
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    prev[n]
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

    #[test]
    fn test_shared_rules_hot_reload() {
        let shared = SharedRules::new(RuleEngine::empty());
        assert_eq!(shared.evaluate("a.sav"), CachePolicy::Normal);
        assert_eq!(shared.evaluate("b.iso"), CachePolicy::Normal);

        let updated = RuleEngine::from_toml_str(
            "[pin]\nextensions = [\".sav\"]\n[never_cache]\nextensions = [\".iso\"]\n",
        )
        .unwrap();
        shared.replace(updated);

        assert_eq!(shared.evaluate("a.sav"), CachePolicy::Pin);
        assert_eq!(shared.evaluate("b.iso"), CachePolicy::NeverCache);
        assert_eq!(shared.summary().pin_extensions, vec!["sav"]);
        assert_eq!(shared.summary().never_cache_extensions, vec!["iso"]);
    }

    #[test]
    fn test_glob_path_matching() {
        let toml = r#"
[pin]
paths = ["saves/slot?.bin"]

[never_cache]
paths = [
  "games/meta/*.txt",
  "games/**/*.pak",
]
"#;
        let engine = RuleEngine::from_toml_str(toml).unwrap();

        // Single-segment wildcard `*`
        assert_eq!(engine.evaluate("games\\meta\\readme.txt"), CachePolicy::NeverCache);
        assert_eq!(engine.evaluate("games/meta/README.TXT"), CachePolicy::NeverCache);
        assert_eq!(engine.evaluate("games\\meta\\config.ini"), CachePolicy::Normal);
        assert_eq!(engine.evaluate("games\\meta\\sub\\readme.txt"), CachePolicy::Normal);

        // Cross-directory wildcard `**`
        assert_eq!(engine.evaluate("games\\a.pak"), CachePolicy::NeverCache);
        assert_eq!(engine.evaluate("games\\meta\\sub\\data.pak"), CachePolicy::NeverCache);
        assert_eq!(engine.evaluate("games\\meta\\sub\\data.dat"), CachePolicy::Normal);

        // Single-char wildcard `?`
        assert_eq!(engine.evaluate("saves\\slot1.bin"), CachePolicy::Pin);
        assert_eq!(engine.evaluate("saves\\slot10.bin"), CachePolicy::Normal);
    }
}
