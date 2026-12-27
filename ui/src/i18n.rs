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
    }

    #[test]
    fn test_lang_toggle_and_labels() {
        assert_eq!(Lang::Zh.toggle(), Lang::En);
        assert_eq!(Lang::En.toggle(), Lang::Zh);
        assert_eq!(Lang::Zh.health_label("healthy"), "健康");
        assert_eq!(Lang::En.health_label("healthy"), "HEALTHY");
    }
}
