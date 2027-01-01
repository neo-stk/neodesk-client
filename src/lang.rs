use hbb_common::regex::Regex;
use std::ops::Deref;

mod ar;
mod be;
mod bg;
mod ca;
mod cn;
mod cs;
mod da;
mod de;
mod el;
mod en;
mod eo;
mod es;
mod et;
mod eu;
mod fa;
mod gu;
mod fr;
mod he;
mod hi;
mod hr;
mod hu;
mod id;
mod it;
mod ja;
mod ko;
mod kz;
mod lt;
mod lv;
mod nb;
mod nl;
mod pl;
mod ptbr;
mod ro;
mod ru;
mod sc;
mod sk;
mod sl;
mod sq;
mod sr;
mod sv;
mod th;
mod tr;
mod tw;
mod uk;
mod ur;
mod vi;
mod ta;
mod ge;
mod fi;
mod ml;

pub const LANGS: &[(&str, &str)] = &[
    ("en", "English"),
    ("it", "Italiano"),
    ("fr", "Français"),
    ("de", "Deutsch"),
    ("nl", "Nederlands"),
    ("nb", "Norsk bokmål"),
    ("zh-cn", "简体中文"),
    ("zh-tw", "繁體中文"),
    ("pt", "Português"),
    ("es", "Español"),
    ("et", "Eesti keel"),
    ("eu", "Euskara"),
    ("hu", "Magyar"),
    ("bg", "Български"),
    ("be", "Беларуская"),
    ("ru", "Русский"),
    ("sk", "Slovenčina"),
    ("id", "Indonesia"),
    ("cs", "Čeština"),
    ("da", "Dansk"),
    ("eo", "Esperanto"),
    ("tr", "Türkçe"),
    ("vi", "Tiếng Việt"),
    ("pl", "Polski"),
    ("ja", "日本語"),
    ("ko", "한국어"),
    ("kz", "Қазақ"),
    ("uk", "Українська"),
    ("ur", "اردو"),
    ("fa", "فارسی"),
    ("ca", "Català"),
    ("el", "Ελληνικά"),
    ("sv", "Svenska"),
    ("sq", "Shqip"),
    ("sr", "Srpski"),
    ("th", "ภาษาไทย"),
    ("sl", "Slovenščina"),
    ("ro", "Română"),
    ("lt", "Lietuvių"),
    ("lv", "Latviešu"),
    ("ar", "العربية"),
    ("he", "עברית"),
    ("hr", "Hrvatski"),
    ("sc", "Sardu"),
    ("ta", "தமிழ்"),
    ("ge", "ქართული"),
    ("fi", "Suomi"),
    ("ml", "മലയാളം"),
    ("hi", "हिंदी"),
    ("gu", "ગુજરાતી"),
];

pub(crate) fn cjk_ui_unavailable() -> bool {
    cfg!(all(
        target_os = "linux",
        target_arch = "aarch64",
        feature = "flutter"
    ))
}

pub(crate) fn is_cjk_lang(lang_or_locale: &str) -> bool {
    let lang = lang_or_locale
        .split(|c| c == '-' || c == '_')
        .next()
        .unwrap_or_default()
        .to_lowercase();
    matches!(lang.as_str(), "zh" | "ja" | "ko")
}

fn resolve_lang(saved_lang: &str, locale: &str, cjk_fallback: bool) -> String {
    let locale = locale.to_lowercase();
    let mut lang = saved_lang.to_lowercase();
    if cjk_fallback && is_cjk_lang(&lang) {
        return "en".to_owned();
    }
    if lang.is_empty() {
        // zh_CN on Linux, zh-Hans-CN on mac, zh_CN_#Hans on Android
        if locale.starts_with("zh") {
            lang = (if locale.contains("tw") {
                "zh-tw"
            } else {
                "zh-cn"
            })
            .to_owned();
        }
    }
    if lang.is_empty() {
        lang = locale
            .split("-")
            .next()
            .map(|x| x.split("_").next().unwrap_or_default())
            .unwrap_or_default()
            .to_owned();
    }
    if cjk_fallback && is_cjk_lang(&lang) {
        "en".to_owned()
    } else if matches!(lang.as_str(), "no" | "nn") {
        // Bokmål is the available Norwegian translation.
        "nb".to_owned()
    } else {
        lang
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn translate(name: String) -> String {
    let locale = sys_locale::get_locale().unwrap_or_default();
    translate_locale(name, &locale)
}

pub fn translate_locale(name: String, locale: &str) -> String {
    let lang = resolve_lang(
        &hbb_common::config::LocalConfig::get_option("lang"),
        locale,
        cjk_ui_unavailable(),
    );
    let m = match lang.as_str() {
        "fr" => fr::T.deref(),
        "zh-cn" => cn::T.deref(),
        "it" => it::T.deref(),
        "zh-tw" => tw::T.deref(),
        "de" => de::T.deref(),
        "nb" => nb::T.deref(),
        "nl" => nl::T.deref(),
        "es" => es::T.deref(),
        "et" => et::T.deref(),
        "eu" => eu::T.deref(),
        "hu" => hu::T.deref(),
        "ru" => ru::T.deref(),
        "eo" => eo::T.deref(),
        "id" => id::T.deref(),
        "br" => ptbr::T.deref(),
        "pt" => ptbr::T.deref(),
        "tr" => tr::T.deref(),
        "cs" => cs::T.deref(),
        "da" => da::T.deref(),
        "sk" => sk::T.deref(),
        "vi" => vi::T.deref(),
        "pl" => pl::T.deref(),
        "ja" => ja::T.deref(),
        "ko" => ko::T.deref(),
        "kz" => kz::T.deref(),
        "uk" => uk::T.deref(),
        "fa" => fa::T.deref(),
        "fi" => fi::T.deref(),
        "ca" => ca::T.deref(),
        "el" => el::T.deref(),
        "sv" => sv::T.deref(),
        "sq" => sq::T.deref(),
        "sr" => sr::T.deref(),
        "th" => th::T.deref(),
        "sl" => sl::T.deref(),
        "ro" => ro::T.deref(),
        "lt" => lt::T.deref(),
        "lv" => lv::T.deref(),
        "ar" => ar::T.deref(),
        "bg" => bg::T.deref(),
        "be" => be::T.deref(),
        "he" => he::T.deref(),
        "hr" => hr::T.deref(),
        "ur" => ur::T.deref(),
        "sc" => sc::T.deref(),
        "ta" => ta::T.deref(),
        "ge" => ge::T.deref(),
        "ml" => ml::T.deref(),
        "hi" => hi::T.deref(),
        "gu" => gu::T.deref(),
        _ => en::T.deref(),
    };
    let (name, placeholder_value) = extract_placeholder(&name);
    let replace = |s: &&str| {
        let mut s = s.to_string();
        if let Some(value) = placeholder_value.as_ref() {
            s = s.replace("{}", &value);
        }
        if !crate::is_rustdesk() {
            s = with_app_name(&name, s, &crate::get_app_name());
        }
        s
    };
    if let Some(v) = m.get(&name as &str) {
        if !v.is_empty() {
            return replace(v);
        }
    }
    if lang != "en" {
        if let Some(v) = en::T.get(&name as &str) {
            if !v.is_empty() {
                return replace(v);
            }
        }
    }
    replace(&name.as_str())
}

/// Puts `values` in place of the `{}` of `text`, in order. A `{}` without a
/// value stays as it is; a value without a `{}` is left out.
pub fn fill(text: &str, values: &[&str]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut values = values.iter();
    let mut parts = text.split("{}").peekable();
    while let Some(part) = parts.next() {
        out.push_str(part);
        if parts.peek().is_some() {
            out.push_str(values.next().copied().unwrap_or("{}"));
        }
    }
    out
}

/// The text of the language key `key` in the app's language, with its `{}`
/// filled with `values` in order: the form of the nd- texts that take a
/// value ("Can't reach {}.").
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn translate_with(key: &str, values: &[&str]) -> String {
    fill(&translate(key.to_owned()), values)
}

/// [`translate_with`] in a given language.
#[cfg(test)]
pub fn translate_with_locale(key: &str, values: &[&str], locale: &str) -> String {
    fill(&translate_locale(key.to_owned(), locale), values)
}

/// Texts that credit RustDesk as upstream: they keep its name and its
/// copyright holder as upstream wrote them (the AGPL notice depends on it).
const UPSTREAM_CREDITS: &[&str] = &[
    "powered_by_me",
    "nd-about-copyright",
    "neodesk_fork_attribution_tip",
];

/// Puts the app's own name where a text says "RustDesk", except in the
/// credits and in the hints about RustDesk Server Pro.
fn with_app_name(name: &str, s: String, app_name: &str) -> String {
    if !s.contains("RustDesk")
        || name.starts_with("upgrade_rustdesk_server_pro")
        || UPSTREAM_CREDITS.contains(&name)
    {
        return s;
    }
    if !app_name.contains("RustDesk") {
        return s.replace("RustDesk", app_name);
    }
    // https://github.com/rustdesk/rustdesk-server-pro/issues/845
    // If app_name contains "RustDesk" (e.g., "RustDesk-Admin"), we need to avoid
    // replacing "RustDesk" within the already-substituted app_name, which would
    // cause duplication like "RustDesk-Admin" -> "RustDesk-Admin-Admin".
    //
    // app_name only contains alphanumeric and hyphen.
    const PLACEHOLDER: &str = "#A-P-P-N-A-M-E#";
    if s.contains(PLACEHOLDER) {
        // It's very unlikely to reach here.
        // Skip replacement to avoid incorrect result.
        return s;
    }
    s.replace(app_name, PLACEHOLDER)
        .replace("RustDesk", app_name)
        .replace(PLACEHOLDER, app_name)
}

// Matching pattern is {}
// Write {value} in the UI and {} in the translation file
//
// Example:
// Write in the UI: translate("There are {24} hours in a day")
// Write in the translation file: ("There are {} hours in a day", "{} hours make up a day")
fn extract_placeholder(input: &str) -> (String, Option<String>) {
    if let Ok(re) = Regex::new(r#"\{(.*?)\}"#) {
        if let Some(captures) = re.captures(input) {
            if let Some(inner_match) = captures.get(1) {
                let name = re.replace(input, "{}").to_string();
                let value = inner_match.as_str().to_string();
                return (name, Some(value));
            }
        }
    }
    (input.to_string(), None)
}

mod test {
    #[test]
    fn test_fill_puts_the_values_in_order() {
        use super::fill;
        assert_eq!(fill("{} answered: {}.", &["Acme", "no"]), "Acme answered: no.");
        // A value that has a {} of its own isn't filled again.
        assert_eq!(fill("{} and {}", &["{}", "b"]), "{} and b");
        assert_eq!(fill("{} and {}", &["a"]), "a and {}");
        assert_eq!(fill("no value", &["a"]), "no value");
    }

    #[test]
    fn test_extract_placeholders() {
        use super::extract_placeholder as f;

        assert_eq!(f(""), ("".to_string(), None));
        assert_eq!(
            f("{3} sessions"),
            ("{} sessions".to_string(), Some("3".to_string()))
        );
        assert_eq!(f(" } { "), (" } { ".to_string(), None));
        // Allow empty value
        assert_eq!(
            f("{} sessions"),
            ("{} sessions".to_string(), Some("".to_string()))
        );
        // Match only the first one
        assert_eq!(
            f("{2} times {4} makes {8}"),
            ("{} times {4} makes {8}".to_string(), Some("2".to_string()))
        );
    }

    #[test]
    fn test_credits_keep_the_rustdesk_name() {
        use super::with_app_name as f;
        let langs = [("en", &*super::en::T), ("de", &*super::de::T), ("pl", &*super::pl::T)];
        for (lang, texts) in langs {
            for key in ["nd-about-copyright", "neodesk_fork_attribution_tip", "powered_by_me"] {
                let text = texts.get(key).copied().unwrap_or_default();
                assert_eq!(f(key, text.to_owned(), "NeoDesk Desktop"), text, "{lang} {key}");
            }
        }
        let credit = "Based on RustDesk, copyright Purslane Ltd. and the RustDesk contributors.";
        assert!(super::en::T["nd-about-copyright"].contains(credit));
        let permission = super::en::T["config_acc"].to_owned();
        assert_eq!(
            f("config_acc", permission, "NeoDesk Desktop"),
            "To control this computer remotely, allow \"Accessibility\" for NeoDesk Desktop."
        );
        assert_eq!(
            f("connecting_status", "RustDesk".to_owned(), "RustDesk-Admin"),
            "RustDesk-Admin"
        );
    }

    /// L519: the hint under the ID field says public servers are off in
    /// NeoDesk, and the app's name does not land inside "Public ... servers".
    #[test]
    fn test_id_hint_says_public_servers_are_off() {
        let hint = super::with_app_name(
            "id_input_tip",
            super::en::T["id_input_tip"].to_owned(),
            "NeoDesk Desktop",
        );
        assert!(
            hint.contains("Public servers (@public) are off in NeoDesk."),
            "{hint}"
        );
        assert!(!hint.contains("NeoDesk Desktop servers"), "{hint}");
        assert!(!hint.contains('\u{2014}'), "{hint}");
    }

    /// The German texts address the reader with "du". "Sie" and the capitalised
    /// forms of "Ihr" read as the formal address wherever they stand, also
    /// where "they", "their" or "it" was meant, so no text has them.
    #[test]
    fn test_german_says_du() {
        let formal =
            super::Regex::new(r"\b(Sie|Ihr|Ihre|Ihren|Ihrem|Ihrer|Ihres|Ihnen)\b").unwrap();
        let mut found: Vec<String> = super::de::T
            .iter()
            .filter(|(_, text)| formal.is_match(text))
            .map(|(key, text)| format!("{key}: {text}"))
            .collect();
        found.sort();
        assert!(
            found.is_empty(),
            "formal address in de.rs:\n{}",
            found.join("\n")
        );
    }

    /// Every text the quick support app and the connection manager show has
    /// a German entry: a missing one falls back to English in a German
    /// window (L554).
    #[test]
    fn test_quick_support_and_consent_window_are_german() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("flutter/lib");
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(root.join("onboarding"))
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map_or(false, |n| n.starts_with("quick_support") && n.ends_with(".dart"))
            })
            .collect();
        files.push(root.join("desktop/pages/cm/cm_widgets.dart"));
        files.push(root.join("desktop/pages/server_page.dart"));
        let call = super::Regex::new(r"\b(?:tr|translate)\(\s*'((?:[^'\\]|\\.)*)'").unwrap();
        let german: std::collections::HashSet<&str> = super::de::T.iter().map(|(k, _)| *k).collect();
        let mut missing: Vec<String> = Vec::new();
        for file in &files {
            let text = std::fs::read_to_string(file).unwrap();
            for c in call.captures_iter(&text) {
                let key = c[1].to_owned();
                if !german.contains(key.as_str()) && !missing.contains(&key) {
                    missing.push(key);
                }
            }
        }
        assert!(files.len() >= 4, "{files:?}");
        missing.sort();
        assert!(missing.is_empty(), "no German text for: {missing:?}");
    }

    /// The server answers OFFLINE for an ID no computer has, so the text
    /// for it says the ID may not exist, in every language: someone who
    /// mistyped the ID doesn't wait for a computer that never comes online.
    #[test]
    fn test_offline_text_says_the_id_may_not_exist() {
        assert_eq!(
            super::en::T["Remote desktop is offline"],
            "The other computer is offline or the ID doesn't exist"
        );
        assert_eq!(
            super::de::T["Remote desktop is offline"],
            "Der andere Computer ist offline oder die ID existiert nicht"
        );
        // The word for the ID in the languages that don't write "ID".
        let id_words = ["ID", "المعرف", "شناسه", "מזהה", "ഐഡി", "ஐடி", "identigilo", "azonosító"];
        let line = super::Regex::new(r#"\("Remote desktop is offline", "([^"]*)"\)"#).unwrap();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lang");
        let mut checked = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(".rs") || name == "template.rs" {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let found = line.captures(&text).map(|c| c[1].to_owned());
            let found = found.unwrap_or_else(|| panic!("{name} has no offline text"));
            assert!(
                id_words.iter().any(|w| found.contains(w)),
                "{name}: {found}"
            );
            checked += 1;
        }
        assert!(checked >= 50, "{checked}");
    }

    #[test]
    fn test_resolve_lang_forces_english_for_saved_cjk_when_target_disables_cjk() {
        use super::resolve_lang as f;

        assert_eq!(f("zh-cn", "en-US", true), "en");
        assert_eq!(f("zh-tw", "en-US", true), "en");
        assert_eq!(f("ja", "en-US", true), "en");
        assert_eq!(f("ko", "en-US", true), "en");
    }

    #[test]
    fn test_resolve_lang_forces_english_for_cjk_locale_when_target_disables_cjk() {
        use super::resolve_lang as f;

        assert_eq!(f("", "zh_CN", true), "en");
        assert_eq!(f("", "ja-JP", true), "en");
        assert_eq!(f("", "ko_KR", true), "en");
    }

    #[test]
    fn norwegian_locales_use_the_bokmal_catalogue() {
        use super::resolve_lang;

        for locale in ["no_NO.UTF-8", "nn-NO", "nb-NO"] {
            assert_eq!(resolve_lang("", locale, false), "nb");
        }
        assert_eq!(resolve_lang("fr", "nn-NO", false), "fr");
    }

    #[test]
    fn test_resolve_lang_preserves_cjk_when_target_allows_cjk() {
        use super::resolve_lang as f;

        assert_eq!(f("zh-cn", "en-US", false), "zh-cn");
        assert_eq!(f("", "zh_TW", false), "zh-tw");
        assert_eq!(f("", "ja-JP", false), "ja");
    }
}
