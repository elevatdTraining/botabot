//! Titles in events come from third parties (issue titles, PR titles): untrusted text, shown as
//! plain text only. [`clean_title`] makes one visible line of at most [`MAX_TITLE_CHARS`] characters.

use unicode_general_category::{GeneralCategory, get_general_category};

/// The most characters a title keeps.
pub const MAX_TITLE_CHARS: usize = 200;

/// Clean a title: newlines and tabs become spaces; control, format (bidi, zero-width), line and
/// paragraph separator characters are dropped; runs of spaces collapse; the result is trimmed and
/// cut to [`MAX_TITLE_CHARS`] characters. Markup is kept as text.
pub fn clean_title(raw: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for c in raw.chars() {
        let c = if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c };
        if c == ' ' {
            pending_space = true;
            continue;
        }
        if matches!(
            get_general_category(c),
            GeneralCategory::Control
                | GeneralCategory::Format
                | GeneralCategory::LineSeparator
                | GeneralCategory::ParagraphSeparator
        ) {
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        out.push(c);
    }
    let cut: String = out.chars().take(MAX_TITLE_CHARS).collect();
    cut.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_is_cleaned_and_capped() {
        assert_eq!(clean_title("Fix login\nnow"), "Fix login now");
        assert_eq!(clean_title("a\u{202E}b\u{200B}c"), "abc");
        assert_eq!(clean_title(&"é".repeat(2000)).chars().count(), MAX_TITLE_CHARS);
        assert_eq!(clean_title("  [x](http://e.vil)  "), "[x](http://e.vil)"); // kept as text; the app never renders it
    }

    #[test]
    fn spaces_collapse_and_tabs_become_spaces() {
        assert_eq!(clean_title("a \t  b\r\nc"), "a b c");
    }
}
