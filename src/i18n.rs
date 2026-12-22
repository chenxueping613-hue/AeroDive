//! Localize presentation only. Protocol values, user data and guard signals stay intact.
use std::sync::{
    atomic::{AtomicU8, Ordering},
    OnceLock,
};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[repr(u8)]
pub enum Language {
    Hans,
    Hant,
    English,
    Japanese,
    Korean,
}
use Language::*;
const LANGS: [Language; 5] = [Hans, Hant, English, Japanese, Korean];
static SELECTED: AtomicU8 = AtomicU8::new(255);
static SYSTEM: OnceLock<Language> = OnceLock::new();

pub fn parse(tag: &str) -> Option<Language> {
    let tag = tag
        .trim()
        .split(['.', '@'])
        .next()?
        .replace('_', "-")
        .to_ascii_lowercase();
    let mut parts = tag.split('-');
    Some(match parts.next()? {
        "zh" | "cmn" => {
            let mut traditional = false;
            for part in parts {
                match part {
                    "hant" | "cht" => return Some(Hant),
                    "hans" | "chs" => return Some(Hans),
                    "hk" | "mo" | "tw" => traditional = true,
                    _ => {}
                }
            }
            if traditional {
                Hant
            } else {
                Hans
            }
        }
        "en" => English,
        "ja" => Japanese,
        "ko" => Korean,
        _ => return None,
    })
}

#[cfg(windows)]
fn system() -> Language {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
        fn LCIDToLocaleName(locale: u32, name: *mut u16, count: i32, flags: u32) -> i32;
    }
    let mut buf = [0u16; 85];
    // SAFETY: Windows writes at most buf.len() UTF-16 units including NUL.
    let n = unsafe {
        LCIDToLocaleName(
            GetUserDefaultUILanguage() as u32,
            buf.as_mut_ptr(),
            buf.len() as i32,
            0,
        )
    };
    if n > 1 {
        parse(&String::from_utf16_lossy(&buf[..n as usize - 1])).unwrap_or(English)
    } else {
        English
    }
}
#[cfg(target_os = "macos")]
fn system() -> Language {
    let tags: Vec<String> =
        crate::macos::call("languages_ui", serde_json::json!({})).unwrap_or_default();
    tags.iter().find_map(|tag| parse(tag)).unwrap_or(English)
}
pub fn current() -> Language {
    LANGS
        .get(SELECTED.load(Ordering::Relaxed) as usize)
        .copied()
        .unwrap_or_else(|| *SYSTEM.get_or_init(system))
}
fn choose(cli: Option<&str>, env: Option<&str>, config: &str) -> anyhow::Result<Option<Language>> {
    let tag = cli.or(env).unwrap_or(config).trim();
    if tag.eq_ignore_ascii_case("auto") || tag.is_empty() {
        return Ok(None);
    }
    parse(tag).map(Some).ok_or_else(|| {
        anyhow::anyhow!("Unsupported language: {tag}. Use auto, zh-CN, zh-TW, en, ja or ko.")
    })
}
pub fn configure(cli: Option<&str>, config: &str) -> anyhow::Result<()> {
    let lang = choose(cli, std::env::var("AERODIVE_LANG").ok().as_deref(), config)?;
    SELECTED.store(lang.map_or(255, |l| l as u8), Ordering::Relaxed);
    Ok(())
}
impl Language {
    pub fn tag(self) -> &'static str {
        ["zh-CN", "zh-TW", "en", "ja", "ko"][self as usize]
    }
    pub fn voice(self) -> &'static str {
        ["zh", "zh", "en", "ja", "ko"][self as usize]
    }
    pub fn name(self) -> &'static str {
        [
            "Simplified Chinese",
            "Traditional Chinese",
            "English",
            "Japanese",
            "Korean",
        ][self as usize]
    }
}
#[cfg(windows)]
pub fn windows_font() -> &'static str {
    match current() {
        Hans => "Microsoft YaHei UI",
        Hant => "Microsoft JhengHei UI",
        English => "Segoe UI",
        Japanese => "Yu Gothic UI",
        Korean => "Malgun Gothic",
    }
}
pub fn mode(value: crate::types::RunMode) -> &'static str {
    use crate::types::RunMode::*;
    match value {
        Drive => DRIVE,
        Approve => APPROVE,
        Guide => GUIDED,
        Background => BG,
    }
    .get()
}
pub struct Text([&'static str; 5]);
impl Text {
    pub fn get(&self) -> &'static str {
        self.0[current() as usize]
    }
    pub fn render(&self, values: &[&dyn std::fmt::Display]) -> String {
        use std::fmt::Write;
        let mut parts = self.get().split("{}");
        let mut out = String::from(parts.next().unwrap());
        for value in values {
            let _ = write!(out, "{value}");
            out.push_str(parts.next().expect("translation argument count"));
        }
        debug_assert!(parts.next().is_none());
        out
    }
}
macro_rules! messages {
    ($($key:ident: $n:literal => [$($s:literal),+];)+)=>{
        $(pub const $key:Text=Text([$($s),+]);)+
        #[cfg(test)]
        #[test]
        fn catalog_has_five_languages_and_matching_arguments(){
            $(for s in $key.0 {
                assert!(!s.trim().is_empty());
                assert_eq!(s.matches("{}").count(),$n,"{}",stringify!($key));
            })+
        }
    }
}
include!("messages.rs");

/// Preserve original diagnostics for clients that rely on the technical detail.
pub fn error_message(raw: &str) -> String {
    if current() == Hans {
        return format!("错误: {raw}");
    }
    let heading = if raw.contains("隐私盾") {
        PRIVACY
    } else if raw.contains("API 预算") {
        BUDGET
    } else if raw.contains("急停") {
        ABORT
    } else if raw.contains("超时") || raw.contains("时长硬熔断") {
        TIMEOUT
    } else if raw.contains("Background") {
        BACKGROUND_ONLY
    } else if raw.contains("Guide") {
        GUIDE_ONLY
    } else if raw.contains("安全") || raw.contains("审批") {
        BLOCKED
    } else {
        return ERROR.render(&[&raw]);
    };
    format!("{} — {raw}", heading.get())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn locale_scripts_regions_and_fallback() {
        for (tag, want) in [
            ("zh_CN.UTF-8", Hans),
            ("zh-SG", Hans),
            ("zh-HK", Hant),
            ("zh-MO", Hant),
            ("ZH_TW", Hant),
            ("zh-Hans-TW", Hans),
            ("zh-Hant-CN", Hant),
            ("ja-JP", Japanese),
            ("ko_KR", Korean),
            ("en-GB", English),
        ] {
            assert_eq!(parse(tag), Some(want));
        }
        assert_eq!(parse("fr-FR").unwrap_or(English), English);
        assert!(choose(Some("invalid"), None, "auto").is_err());
    }
    #[test]
    fn explicit_auto_resets_lower_priority_override() {
        assert_eq!(choose(Some("auto"), Some("en"), "zh").unwrap(), None);
        assert_eq!(choose(None, Some("ko"), "ja").unwrap(), Some(Korean));
        assert_eq!(choose(Some("zh-TW"), Some("en"), "ko").unwrap(), Some(Hant));
        assert_eq!(choose(None, None, "ja").unwrap(), Some(Japanese));
    }
    #[test]
    fn never_interpolate_user_data() {
        assert_eq!(Text(["{}::{}"; 5]).render(&[&"{}", &"&"]), "{}::&");
    }
}
