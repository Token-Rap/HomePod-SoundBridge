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
    pub fn resolve(self, detect: impl FnOnce() -> Locale) -> Locale {
        match self {
            Self::System => detect(),
            Self::English => Locale::English,
            Self::SimplifiedChinese => Locale::Chinese,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Locale {
    #[default]
    English,
    Chinese,
}

impl Locale {
    pub fn system() -> Self {
        let mut count = 0;
        let mut len = 0;
        // Windows returns the user's display languages in preference order.
        if unsafe {
            GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, null_mut(), &mut len)
        } == 0
        {
            return Self::English;
        }
        let mut names = vec![0; len as usize];
        if unsafe {
            GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, names.as_mut_ptr(), &mut len)
        } == 0
            || count == 0
        {
            return Self::English;
        }
        Self::from_display_languages(&names)
    }

    fn from_display_languages(names: &[u16]) -> Self {
        let Some(end) = names.iter().position(|&unit| unit == 0) else {
            return Self::English;
        };
        let Ok(name) = String::from_utf16(&names[..end]) else {
            return Self::English;
        };
        let name = name.to_ascii_lowercase();
        if matches!(name.as_str(), "zh-hans" | "zh-cn" | "zh-sg" | "zh-chs")
            || name.starts_with("zh-hans-")
        {
            Self::Chinese
        } else {
            Self::English
        }
    }

    pub fn text(self, english: &'static str, chinese: &'static str) -> &'static str {
        match self {
            Self::English => english,
            Self::Chinese => chinese,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_uses_only_the_primary_display_language() {
        for (names, expected) in [
            ("zh-CN\0en-US\0\0", Locale::Chinese),
            ("zh-Hans\0en-US\0\0", Locale::Chinese),
            ("ZH-hans-SG\0\0", Locale::Chinese),
            ("zh-SG\0\0", Locale::Chinese),
            ("en-GB\0zh-CN\0\0", Locale::English),
            ("fr-FR\0zh-CN\0\0", Locale::English),
            ("zh-Hant\0zh-CN\0\0", Locale::English),
            ("zh-TW\0\0", Locale::English),
            ("zh-HK\0\0", Locale::English),
            ("", Locale::English),
            ("zh-CN", Locale::English),
            ("\0\0", Locale::English),
        ] {
            let names: Vec<u16> = names.encode_utf16().collect();
            assert_eq!(Locale::from_display_languages(&names), expected);
        }
        assert_eq!(
            Locale::from_display_languages(&[0xd800, 0]),
            Locale::English
        );
    }

    #[test]
    fn manual_preferences_do_not_detect_the_system_language() {
        assert_eq!(Language::default(), Language::System);
        assert_eq!(
            Language::English.resolve(|| unreachable!()),
            Locale::English
        );
        assert_eq!(
            Language::SimplifiedChinese.resolve(|| unreachable!()),
            Locale::Chinese
        );
        assert_eq!(
            Language::System.resolve(|| Locale::Chinese),
            Locale::Chinese
        );
    }
}
