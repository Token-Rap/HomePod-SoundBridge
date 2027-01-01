use std::ptr::null_mut;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Language {
    #[default]
    System,
    English,
    #[serde(rename = "zh-Hans")]
    SimplifiedChinese,
}

impl Language {
    pub fn current(self) -> UiLocale {
        self.resolve(|| {
            std::env::var("SOUNDBRIDGE_LANG")
                .map_or_else(|_| UiLocale::system(), |value| UiLocale::parse(&value))
        })
    }

    pub fn resolve(self, detect: impl FnOnce() -> UiLocale) -> UiLocale {
        match self {
            Self::System => detect(),
            Self::English => UiLocale::En,
            Self::SimplifiedChinese => UiLocale::Zh,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum UiLocale {
    #[default]
    En,
    Zh,
}

impl UiLocale {
    pub fn system() -> Self {
        let mut count = 0;
        let mut len = 0;
        // Windows returns the user's display languages in preference order.
        if unsafe {
            GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, null_mut(), &mut len)
        } == 0
        {
            return Self::En;
        }
        let mut names = vec![0; len as usize];
        if unsafe {
            GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, names.as_mut_ptr(), &mut len)
        } == 0
            || count == 0
        {
            return Self::En;
        }
        Self::from_display_languages(&names)
    }

    fn from_display_languages(names: &[u16]) -> Self {
        let Some(end) = names.iter().position(|&unit| unit == 0) else {
            return Self::En;
        };
        let Ok(name) = String::from_utf16(&names[..end]) else {
            return Self::En;
        };
        let name = name.to_ascii_lowercase();
        if matches!(name.as_str(), "zh-hans" | "zh-cn" | "zh-sg" | "zh-chs")
            || name.starts_with("zh-hans-")
        {
            Self::Zh
        } else {
            Self::En
        }
    }

    pub fn parse(value: &str) -> Self {
        let normalized = value.trim().to_ascii_lowercase();
        if normalized == "en"
            || normalized.starts_with("en-")
            || normalized.starts_with("en_")
            || normalized == "english"
        {
            Self::En
        } else {
            Self::Zh
        }
    }

    pub const fn is_english(self) -> bool {
        matches!(self, Self::En)
    }

    pub const fn pick<'a>(self, zh: &'a str, en: &'a str) -> &'a str {
        match self {
            Self::Zh => zh,
            Self::En => en,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_uses_only_the_primary_display_language() {
        for (names, expected) in [
            ("zh-CN\0en-US\0\0", UiLocale::Zh),
            ("zh-Hans\0en-US\0\0", UiLocale::Zh),
            ("ZH-hans-SG\0\0", UiLocale::Zh),
            ("zh-SG\0\0", UiLocale::Zh),
            ("en-GB\0zh-CN\0\0", UiLocale::En),
            ("fr-FR\0zh-CN\0\0", UiLocale::En),
            ("zh-Hant\0zh-CN\0\0", UiLocale::En),
            ("zh-TW\0\0", UiLocale::En),
            ("zh-HK\0\0", UiLocale::En),
            ("", UiLocale::En),
            ("zh-CN", UiLocale::En),
            ("\0\0", UiLocale::En),
        ] {
            let names: Vec<u16> = names.encode_utf16().collect();
            assert_eq!(UiLocale::from_display_languages(&names), expected);
        }
        assert_eq!(UiLocale::from_display_languages(&[0xd800, 0]), UiLocale::En);
    }

    #[test]
    fn manual_preferences_do_not_detect_the_system_language() {
        assert_eq!(Language::default(), Language::System);
        assert_eq!(Language::English.resolve(|| unreachable!()), UiLocale::En);
        assert_eq!(
            Language::SimplifiedChinese.resolve(|| unreachable!()),
            UiLocale::Zh
        );
        assert_eq!(Language::System.resolve(|| UiLocale::Zh), UiLocale::Zh);
    }
}
