//! OS facts the core leaves to the app: the UI language (for `Language::Auto`)
//! and the PC name.

use gitignored_backup_core::config::AppSettings;

/// Whether a language tag (`ja-JP`, `ja_JP.UTF-8`, `ja`) is Japanese.
#[cfg_attr(windows, allow(dead_code))] // Windows asks the OS for a LANGID instead
pub fn is_japanese_tag(tag: &str) -> bool {
    let t = tag.trim().to_ascii_lowercase();
    t == "ja" || t.starts_with("ja-") || t.starts_with("ja_") || t.starts_with("ja.")
}

/// Whether the OS user interface language is Japanese
/// (`GetUserDefaultUILanguage`: the Windows display language).
#[cfg(windows)]
pub fn os_prefers_japanese() -> bool {
    // SAFETY: no arguments, returns a LANGID.
    let langid = unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() };
    // PRIMARYLANGID: the low 10 bits; LANG_JAPANESE = 0x11.
    langid & 0x3ff == 0x11
}

/// Whether the OS user interface language is Japanese (the first preferred
/// language, as macOS apps see it; GUI apps usually have no `LANG`).
#[cfg(target_os = "macos")]
pub fn os_prefers_japanese() -> bool {
    let langs = objc2_foundation::NSLocale::preferredLanguages();
    langs
        .firstObject()
        .is_some_and(|l| is_japanese_tag(&l.to_string()))
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn os_prefers_japanese() -> bool {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty())
        .is_some_and(|v| is_japanese_tag(&v))
}

/// PC name for `backup.json` and the logs: the override or the environment
/// (`AppSettings::host_name`), else the OS host name (macOS GUI apps have no
/// `HOSTNAME`).
pub fn host_name(app: &AppSettings) -> String {
    let name = app.host_name();
    if name != "unknown-host" {
        return name;
    }
    os_host_name().unwrap_or(name)
}

#[cfg(unix)]
fn os_host_name() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is valid for `buf.len()` bytes.
    let r = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if r != 0 {
        return None;
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    let s = String::from_utf8_lossy(&buf[..end]);
    // "MacBook-Pro.local" -> "MacBook-Pro"
    let s = s.strip_suffix(".local").unwrap_or(&s).trim().to_string();
    (!s.is_empty()).then_some(s)
}

#[cfg(not(unix))]
fn os_host_name() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::is_japanese_tag;

    #[test]
    fn language_tags() {
        for t in ["ja-JP", "ja", "ja_JP.UTF-8", "JA-jp"] {
            assert!(is_japanese_tag(t), "{t}");
        }
        for t in ["en-US", "fr-FR", "", "jv-ID", "C"] {
            assert!(!is_japanese_tag(t), "{t}");
        }
    }
}
