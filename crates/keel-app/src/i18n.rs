// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! UI strings live in JSON files, one per language.
//!
//! English (`en`) is the source. Every other file is a machine draft and is
//! marked that way inside `_meta`. A missing key falls back to English, then
//! to the key itself, so a half-finished translation still runs.
//!
//! The system language is only a hint. `zh-TW` and other locales we do not
//! ship stay on English. We do not remap them onto a different locale.

use std::collections::BTreeMap;

use serde_json::Value;

#[derive(Clone, Debug)]
pub struct I18n {
    locale: String,
    catalogs: BTreeMap<String, BTreeMap<String, String>>,
}

impl I18n {
    pub fn load() -> Self {
        let mut catalogs = BTreeMap::new();
        for (id, text) in FILES {
            catalogs.insert((*id).to_string(), parse(text));
        }
        Self {
            locale: "en".to_string(),
            catalogs,
        }
    }

    pub fn set_locale(&mut self, locale: &str) {
        if self.catalogs.contains_key(locale) {
            self.locale = locale.to_string();
        } else if locale.is_empty() {
            let tag = system_locale_tag();
            self.locale = resolve_system(&tag, &self.catalogs);
        } else {
            self.locale = resolve_system(locale, &self.catalogs);
        }
    }

    pub fn locale(&self) -> &str {
        &self.locale
    }

    pub fn locales(&self) -> Vec<String> {
        self.catalogs.keys().cloned().collect()
    }

    pub fn language_name(&self, locale: &str) -> String {
        self.catalogs
            .get(locale)
            .and_then(|cat| cat.get("language.name"))
            .cloned()
            .unwrap_or_else(|| locale.to_string())
    }

    pub fn t(&self, key: &str) -> String {
        lookup(&self.catalogs, &self.locale, key)
            .or_else(|| lookup(&self.catalogs, "en", key))
            .unwrap_or_else(|| key.to_string())
    }
}

fn lookup(
    catalogs: &BTreeMap<String, BTreeMap<String, String>>,
    locale: &str,
    key: &str,
) -> Option<String> {
    catalogs.get(locale)?.get(key).cloned()
}

fn parse(text: &str) -> BTreeMap<String, String> {
    let value: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let mut out = BTreeMap::new();
    if let Some(map) = value.as_object() {
        for (key, item) in map {
            if key.starts_with('_') {
                continue;
            }
            if let Some(text) = item.as_str() {
                out.insert(key.clone(), text.to_string());
            }
        }
    }
    out
}

/// Map a system tag such as `es_MX.UTF-8` onto a catalog we actually have.
pub fn resolve_system(tag: &str, catalogs: &BTreeMap<String, BTreeMap<String, String>>) -> String {
    let tag = tag.trim().replace('_', "-");
    let tag = tag.split('.').next().unwrap_or("").to_string();
    let lower = tag.to_ascii_lowercase();
    // Do not fold zh-TW, zh-HK, or a generic zh onto zh-CN.
    if lower == "zh" || lower.starts_with("zh-cn") || lower.starts_with("zh-hans") {
        return pick(catalogs, "zh-CN");
    }
    if lower.starts_with("zh-") {
        return "en".to_string();
    }
    let candidates = [
        tag.as_str(),
        // es-MX stays es-MX; a bare "es" can use es-ES.
        match lower.as_str() {
            "en" | "en-us" => "en",
            "en-gb" => "en-GB",
            "es" | "es-es" => "es-ES",
            "es-mx" => "es-MX",
            "es-ar" => "es-AR",
            "fi" | "fi-fi" => "fi",
            "de" | "de-de" => "de-DE",
            "de-at" => "de-AT",
            "de-ch" => "de-CH",
            "fr-ch" => "fr-CH",
            _ => "",
        },
    ];
    for candidate in candidates {
        if !candidate.is_empty() && catalogs.contains_key(candidate) {
            return candidate.to_string();
        }
    }
    // Language-only prefix, but never for "zh" (handled above) or "fr"
    // (we only have Swiss French, and only when the region is CH).
    let lang = lower.split('-').next().unwrap_or("");
    if lang != "zh" && lang != "fr" {
        if let Some(found) = catalogs
            .keys()
            .find(|id| id.to_ascii_lowercase().starts_with(lang) && !lang.is_empty())
        {
            return found.clone();
        }
    }
    "en".to_string()
}

fn pick(catalogs: &BTreeMap<String, BTreeMap<String, String>>, id: &str) -> String {
    if catalogs.contains_key(id) {
        id.to_string()
    } else {
        "en".to_string()
    }
}

fn system_locale_tag() -> String {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(key) {
            if !value.is_empty() && value != "C" && value != "POSIX" {
                return value;
            }
        }
    }
    "en".to_string()
}

const FILES: &[(&str, &str)] = &[
    ("en", include_str!("../../../assets/locales/en.json")),
    ("en-GB", include_str!("../../../assets/locales/en-GB.json")),
    ("es-ES", include_str!("../../../assets/locales/es-ES.json")),
    ("es-MX", include_str!("../../../assets/locales/es-MX.json")),
    ("es-AR", include_str!("../../../assets/locales/es-AR.json")),
    ("fi", include_str!("../../../assets/locales/fi.json")),
    ("de-DE", include_str!("../../../assets/locales/de-DE.json")),
    ("de-AT", include_str!("../../../assets/locales/de-AT.json")),
    ("de-CH", include_str!("../../../assets/locales/de-CH.json")),
    ("fr-CH", include_str!("../../../assets/locales/fr-CH.json")),
    ("zh-CN", include_str!("../../../assets/locales/zh-CN.json")),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_locale_covers_english_and_is_marked_for_review() {
        let i18n = I18n::load();
        let english = i18n.catalogs.get("en").unwrap();
        for (id, catalog) in &i18n.catalogs {
            let missing: Vec<_> = english
                .keys()
                .filter(|key| !catalog.contains_key(*key))
                .collect();
            assert!(missing.is_empty(), "{id} is missing {missing:?}");
            let raw = FILES.iter().find(|(name, _)| *name == id).unwrap().1;
            if *id != "en" {
                assert!(
                    raw.contains("native-speaker"),
                    "{id} is not marked for review"
                );
            }
        }
    }

    #[test]
    fn system_tags_do_not_guess_a_political_locale() {
        let i18n = I18n::load();
        assert_eq!(resolve_system("zh_TW.UTF-8", &i18n.catalogs), "en");
        assert_eq!(resolve_system("zh_HK", &i18n.catalogs), "en");
        assert_eq!(resolve_system("zh_CN.UTF-8", &i18n.catalogs), "zh-CN");
        assert_eq!(resolve_system("fr_FR.UTF-8", &i18n.catalogs), "en");
        assert_eq!(resolve_system("fr_CH.UTF-8", &i18n.catalogs), "fr-CH");
        assert_eq!(resolve_system("es_AR.UTF-8", &i18n.catalogs), "es-AR");
        assert_eq!(resolve_system("de_AT", &i18n.catalogs), "de-AT");
        assert_eq!(resolve_system("en_GB.UTF-8", &i18n.catalogs), "en-GB");
    }

    #[test]
    fn missing_keys_fall_back_to_english() {
        let mut i18n = I18n::load();
        i18n.set_locale("fi");
        assert_eq!(i18n.t("this.key.does.not.exist"), "this.key.does.not.exist");
        assert!(!i18n.t("balance").is_empty());
    }
}
