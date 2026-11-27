//! Pattern sets: exclusion presets (ch.7), secret patterns (11.16), and
//! helpers to build `Gitignore` matchers.
//!
//! Every matcher here is built with root `.`, which makes the `ignore` crate
//! skip its own prefix stripping; callers always pass a path that is already
//! relative to the directory the patterns belong to.
//!
//! Every line goes through [`translate_line`] first, so that globset (used by
//! the `ignore` crate) reads it the way Git's `wildmatch` does.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use ignore::gitignore::{Gitignore, GitignoreBuilder, Glob};
use serde::{Deserialize, Serialize};

use super::ScanError;

/// Category of an exclusion preset (ch.7 table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetCategory {
    JavaScript,
    Python,
    /// "Rust / Java"
    RustJava,
    /// "Other"
    Other,
}

impl PresetCategory {
    pub const ALL: [PresetCategory; 4] = [
        PresetCategory::JavaScript,
        PresetCategory::Python,
        PresetCategory::RustJava,
        PresetCategory::Other,
    ];
}

/// Patterns (gitignore syntax) of one preset category.
pub fn preset_patterns(category: PresetCategory) -> &'static [&'static str] {
    match category {
        PresetCategory::JavaScript => &["node_modules/", ".next/", ".nuxt/", "dist/"],
        PresetCategory::Python => &[".venv/", "venv/", "__pycache__/", "*.pyc"],
        PresetCategory::RustJava => &["target/", "build/", ".gradle/"],
        PresetCategory::Other => &[".DS_Store", "Thumbs.db", "*.log", ".cache/"],
    }
}

/// Secret-looking file patterns (11.16), gitignore syntax, matched
/// case-insensitively. The `!` lines carve out the harmless `.env` templates.
pub const DEFAULT_SECRET_PATTERNS: &[&str] = &[
    ".env",
    ".env.*",
    "!.env.example",
    "!.env.sample",
    "!.env.template",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "id_rsa",
    "id_ecdsa",
    "id_ed25519",
    "*.keystore",
    "*.jks",
    "credentials.json",
    "service-account*.json",
    ".npmrc",
    ".pypirc",
    ".netrc",
    "*.tfvars",
    "*.tfstate",
];

fn builder(case_insensitive: bool) -> GitignoreBuilder {
    let mut b = GitignoreBuilder::new(".");
    // Must be set before lines are added.
    b.case_insensitive(case_insensitive)
        .expect("case_insensitive never fails");
    b
}

/// Rewrites one gitignore line so that the `ignore`/globset parser reads it
/// the way Git's `wildmatch` does. Returns `None` for a line that can never
/// match anything in Git (it is then simply dropped).
///
/// Differences handled:
/// - `{` and `}` are literals in Git, but globset expands `{a,b}` and rejects
///   an unclosed `{`. They are escaped outside bracket expressions.
/// - Inside `[...]` a backslash escapes the next character in Git (e.g.
///   `[\]]`), while globset treats it literally. Bracket expressions are
///   re-emitted with escapes resolved (`]` first, `-` last).
/// - Git matches with `WM_PATHNAME`, where a bracket expression never
///   matches `/`. A negated class gets `/` added to its set; `/` members of a
///   non-negated class are removed, and if nothing is left the line can never
///   match and is dropped.
/// - An unclosed `[` is a literal.
pub(crate) fn translate_line(line: &str) -> Option<String> {
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(line.len() + 4);
    let mut i = 0;
    while i < n {
        let c = chars[i];
        match c {
            '\\' => {
                out.push('\\');
                if i + 1 < n {
                    out.push(chars[i + 1]);
                }
                i += 2;
            }
            '{' | '}' => {
                out.push('\\');
                out.push(c);
                i += 1;
            }
            '[' => match translate_class(&chars, i) {
                Some((Some(class), next)) => {
                    out.push_str(&class);
                    i = next;
                }
                Some((None, _)) => return None,
                None => {
                    out.push_str("\\[");
                    i += 1;
                }
            },
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(out)
}

/// Parses a Git bracket expression starting at `chars[start] == '['`.
/// Returns `None` if it is unclosed, `Some((None, _))` if it can never match,
/// otherwise the globset spelling and the index after the closing `]`.
fn translate_class(chars: &[char], start: usize) -> Option<(Option<String>, usize)> {
    let n = chars.len();
    let mut j = start + 1;
    let negated = j < n && (chars[j] == '!' || chars[j] == '^');
    if negated {
        j += 1;
    }
    let mut singles: Vec<char> = Vec::new();
    let mut ranges: Vec<(char, char)> = Vec::new();
    let mut posix: Vec<String> = Vec::new();
    let mut first = true;
    loop {
        if j >= n {
            return None;
        }
        let c = chars[j];
        if c == ']' && !first {
            j += 1;
            break;
        }
        first = false;
        if c == '[' && j + 1 < n && chars[j + 1] == ':' {
            // POSIX class such as [:alpha:]; globset understands these.
            if let Some(len) = chars[j + 2..]
                .windows(2)
                .position(|w| w == [':', ']'])
                .map(|p| p + 4)
            {
                posix.push(chars[j..j + len].iter().collect());
                j += len;
                continue;
            }
        }
        let mut lo = c;
        if c == '\\' && j + 1 < n {
            j += 1;
            lo = chars[j];
        }
        j += 1;
        if j + 1 < n && chars[j] == '-' && chars[j + 1] != ']' {
            let mut k = j + 1;
            let mut hi = chars[k];
            if hi == '\\' && k + 1 < n {
                k += 1;
                hi = chars[k];
            }
            ranges.push((lo, hi));
            j = k + 1;
        } else {
            singles.push(lo);
        }
    }
    if negated {
        if !singles.contains(&'/') {
            singles.push('/');
        }
    } else {
        singles.retain(|&c| c != '/');
        if singles.is_empty() && ranges.is_empty() && posix.is_empty() {
            return Some((None, j));
        }
    }
    let mut s = String::from("[");
    if negated {
        s.push('!');
    }
    if singles.contains(&']') {
        s.push(']');
    }
    for &c in singles.iter().filter(|&&c| c != ']' && c != '-') {
        s.push(c);
    }
    for (lo, hi) in &ranges {
        s.push(*lo);
        s.push('-');
        s.push(*hi);
    }
    for p in &posix {
        s.push_str(p);
    }
    if singles.contains(&'-') {
        s.push('-');
    }
    s.push(']');
    Some((Some(s), j))
}

/// A matcher plus the original spelling of each translated line, so that
/// skip reasons show what the user wrote.
pub(crate) struct Patterns {
    pub gi: Gitignore,
    originals: HashMap<String, String>,
}

impl Patterns {
    pub fn original(&self, glob: &Glob) -> String {
        self.originals
            .get(glob.original())
            .cloned()
            .unwrap_or_else(|| glob.original().to_string())
    }
}

/// Builds a matcher from user/app supplied lines; any invalid line is an error.
pub(crate) fn build_strict<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    case_insensitive: bool,
) -> Result<Patterns, ScanError> {
    let mut b = builder(case_insensitive);
    let mut originals = HashMap::new();
    for line in lines {
        let Some(t) = translate_line(line) else {
            continue;
        };
        b.add_line(None, &t)
            .map_err(|e| ScanError::InvalidPattern {
                pattern: line.to_string(),
                message: e.to_string(),
            })?;
        originals.insert(t, line.to_string());
    }
    let gi = b.build().map_err(|e| ScanError::InvalidPattern {
        pattern: String::new(),
        message: e.to_string(),
    })?;
    Ok(Patterns { gi, originals })
}

/// Builds a matcher from a gitignore-format file. Like Git, invalid lines are
/// dropped (reported as warnings) and the rest still apply. Lines are split
/// on `\n` with one trailing `\r` removed and a leading UTF-8 BOM skipped, as
/// in Git's `add_patterns_from_buffer`.
pub(crate) fn build_from_file(
    path: &Path,
    case_insensitive: bool,
) -> (Option<Gitignore>, Vec<String>) {
    let mut warnings = Vec::new();
    let data = match fs::read(path) {
        Ok(d) => d,
        Err(e) => return (None, vec![e.to_string()]),
    };
    let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&data);
    let mut b = builder(case_insensitive);
    for (i, raw) in data.split(|&c| c == b'\n').enumerate() {
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        let line = String::from_utf8_lossy(raw);
        let Some(t) = translate_line(&line) else {
            continue;
        };
        if let Err(e) = b.add_line(Some(path.to_path_buf()), &t) {
            warnings.push(format!("line {}: {e}", i + 1));
        }
    }
    match b.build() {
        Ok(gi) if gi.is_empty() => (None, warnings),
        Ok(gi) => (Some(gi), warnings),
        Err(e) => {
            warnings.push(e.to_string());
            (None, warnings)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::translate_line;

    #[test]
    fn translates_git_wildmatch_syntax() {
        let t = |s: &str| translate_line(s);
        assert_eq!(t("*.{a,b}").as_deref(), Some(r"*.\{a,b\}"));
        assert_eq!(t("x{y").as_deref(), Some(r"x\{y"));
        assert_eq!(t(r"\{a").as_deref(), Some(r"\{a"));
        assert_eq!(t(r"[\]]z").as_deref(), Some("[]]z"));
        assert_eq!(t("[]]x").as_deref(), Some("[]]x"));
        assert_eq!(t("[!]]y").as_deref(), Some("[!]/]y"));
        assert_eq!(t("[a-c-]").as_deref(), Some("[a-c-]"));
        assert_eq!(t("[[:digit:]x]").as_deref(), Some("[x[:digit:]]"));
        assert_eq!(t("a[/]b"), None);
        assert_eq!(t("a[/c]b").as_deref(), Some("a[c]b"));
        assert_eq!(t("[abc").as_deref(), Some(r"\[abc"));
        assert_eq!(t("!keep{1}").as_deref(), Some(r"!keep\{1\}"));
        assert_eq!(
            t("{{cookiecutter.slug}}/").as_deref(),
            Some(r"\{\{cookiecutter.slug\}\}/")
        );
    }
}
