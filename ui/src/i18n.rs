use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    En,
    Zh,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UiPrefs {
    lang: Lang,
}

fn prefs_path() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("TideCache")
        .join("ui_prefs.json")
}

pub fn load_lang_pref() -> Lang {
    let p = prefs_path();
    if let Ok(raw) = std::fs::read_to_string(p) {
        if let Ok(prefs) = serde_json::from_str::<UiPrefs>(&raw) {
            return prefs.lang;
        }
    }
    if let Ok(env_lang) = std::env::var("LANG").or_else(|_| std::env::var("LC_ALL")) {
        let lower = env_lang.to_ascii_lowercase();
        if lower.starts_with("en") {
            return Lang::En;
        }
    }
    Lang::Zh
}

pub fn save_lang_pref(lang: Lang) {
    let p = prefs_path();
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(&UiPrefs { lang }) {
        let _ = std::fs::write(p, json);
    }
}

impl Lang {
    pub fn toggle(self) -> Self {
        match self {
            Lang::En => Lang::Zh,
            Lang::Zh => Lang::En,
        }
    }

    pub fn toggle_label(self) -> &'static str {
        match self {
            Lang::En => "中文",
            Lang::Zh => "EN",
        }
    }

    pub fn tr(self, en: &'static str, zh: &'static str) -> &'static str {
        match self {
            Lang::En => en,
            Lang::Zh => zh,
        }
    }

    pub fn health_label(self, health: &str) -> &'static str {
        match (self, health) {
            (Lang::En, "healthy") => "HEALTHY",
            (Lang::En, "degraded") => "DEGRADED",
            (Lang::En, _) => "OFFLINE",
            (Lang::Zh, "healthy") => "健康",
            (Lang::Zh, "degraded") => "降级",
            (Lang::Zh, _) => "离线",
        }
    }

    pub fn tbw_level_label(self, level: &str) -> &'static str {
        match (self, level) {
            (Lang::En, "normal") => "NORMAL",
            (Lang::En, "soft") => "SOFT (70%)",
            (Lang::En, "hard") => "HARD (100%)",
            (Lang::Zh, "normal") => "正常",
            (Lang::Zh, "soft") => "软限制 (70%)",
            (Lang::Zh, "hard") => "硬限制 (100%)",
            _ => "UNKNOWN",
        }
    }

    pub fn err_semicolon_ext(self, label: &str, tok: &str) -> String {
        match self {
            Lang::En => format!(
                "{}: invalid separator ';' in '{}' — use commas ',' (e.g. .ini, .cfg, .json)",
                label, tok
            ),
            Lang::Zh => format!(
                "{}：'{}' 中包含非法分隔符 ';'，请使用逗号分隔（例如 .ini, .cfg, .json）",
                label, tok
            ),
        }
    }

    pub fn err_missing_dot(self, label: &str, tok: &str) -> String {
        match self {
            Lang::En => format!(
                "{}: extension '{}' must start with '.' (e.g. .ini, .cfg, .json)",
                label, tok
            ),
            Lang::Zh => format!(
                "{}：扩展名 '{}' 必须以 '.' 开头（例如 .ini, .cfg, .json）",
                label, tok
            ),
        }
    }

    pub fn err_ext_len(self, label: &str, tok: &str) -> String {
        match self {
            Lang::En => format!(
                "{}: extension '{}' length must be 1..15 chars after '.'",
                label, tok
            ),
            Lang::Zh => format!("{}：扩展名 '{}' 长度需在 '.' 后 1~15 个字符之间", label, tok),
        }
    }

    pub fn err_ext_chars(self, label: &str, tok: &str) -> String {
        match self {
            Lang::En => format!(
                "{}: extension '{}' contains invalid characters (allowed: letters, digits, '_', '-')",
                label, tok
            ),
            Lang::Zh => format!(
                "{}：扩展名 '{}' 包含非法字符（仅允许字母、数字、'_'、'-'）",
                label, tok
            ),
        }
    }

    pub fn err_semicolon_path(self, label: &str, tok: &str) -> String {
        match self {
            Lang::En => format!(
                "{}: invalid separator ';' in '{}' — use commas ',' to separate patterns",
                label, tok
            ),
            Lang::Zh => format!(
                "{}：'{}' 中包含非法分隔符 ';'，请使用逗号分隔路径或 glob 规则",
                label, tok
            ),
        }
    }

    pub fn err_illegal_path(self, label: &str, tok: &str) -> String {
        match self {
            Lang::En => format!("{}: path pattern '{}' contains illegal characters", label, tok),
            Lang::Zh => format!("{}：路径规则 '{}' 包含非法字符", label, tok),
        }
    }

    pub fn err_empty_path(self, label: &str, tok: &str) -> String {
        match self {
            Lang::En => format!("{}: path pattern '{}' is empty", label, tok),
            Lang::Zh => format!("{}：路径规则 '{}' 不能为空", label, tok),
        }
    }

    pub fn err_bad_segment(self, label: &str, tok: &str) -> String {
        match self {
            Lang::En => format!(
                "{}: path pattern '{}' cannot contain empty segments '//' or '..'",
                label, tok
            ),
            Lang::Zh => format!("{}：路径规则 '{}' 不能包含空段 '//' 或 '..'", label, tok),
        }
    }

    pub fn err_conflict_ext(self, ext: &str) -> String {
        match self {
            Lang::En => format!(
                "Conflict: extension '{}' is listed in both [pin] and [never_cache]",
                ext
            ),
            Lang::Zh => format!(
                "规则冲突：扩展名 '{}' 同时出现在「常驻 SSD」和「不缓存」中",
                ext
            ),
        }
    }

    pub fn err_conflict_path(self, path: &str) -> String {
        match self {
            Lang::En => format!(
                "Conflict: path '{}' is listed in both [pin] and [never_cache]",
                path
            ),
            Lang::Zh => format!(
                "规则冲突：路径 '{}' 同时出现在「常驻 SSD」和「不缓存」中",
                path
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lang_prefs_json_matches_tray() {
        let zh_json = serde_json::to_string(&UiPrefs { lang: Lang::Zh }).unwrap();
        assert_eq!(zh_json, r#"{"lang":"zh"}"#);
        let en_json = serde_json::to_string(&UiPrefs { lang: Lang::En }).unwrap();
        assert_eq!(en_json, r#"{"lang":"en"}"#);

        let parsed: UiPrefs = serde_json::from_str(r#"{"lang":"en"}"#).unwrap();
        assert_eq!(parsed.lang, Lang::En);
        assert_eq!(Lang::Zh.toggle(), Lang::En);
        assert_eq!(Lang::En.toggle_label(), "中文");
        assert_eq!(Lang::Zh.toggle_label(), "EN");
        assert_eq!(Lang::Zh.health_label("healthy"), "健康");
        assert_eq!(Lang::En.tbw_level_label("soft"), "SOFT (70%)");
    }
}
