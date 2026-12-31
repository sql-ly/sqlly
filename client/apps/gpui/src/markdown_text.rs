//! Markdown on screen. The text may be somebody else's (a shared dashboard or
//! notebook, a cell of a database, a model's answer), and a link in it can name
//! any address the system opens, `file:` and other programs' included.

use gpui::{ElementId, SharedString};
use gpui_component::text::TextView;

/// Whether a link in Markdown may be opened: web pages and mail only.
fn may_open(url: &str) -> bool {
    let url = url.trim();
    !url.starts_with('#') && sqlly_services::report::text::safe_link(url).is_some()
}

/// Rendered Markdown. A link that may not be opened is drawn as plain text.
pub(crate) fn markdown_text(id: impl Into<ElementId>, text: impl Into<SharedString>) -> TextView {
    TextView::markdown(id, text).link(|link, _| may_open(&link.url).then(|| link.clone()))
}

#[cfg(test)]
mod tests {
    use super::may_open;

    #[test]
    fn only_web_and_mail_links_open() {
        for url in [
            "https://sqlly.app/docs",
            "HTTP://example.com",
            "mailto:a@example.com",
        ] {
            assert!(may_open(url), "{url}");
        }
        for url in [
            "file:///etc/passwd",
            "file://host/share/tool.exe",
            "\\\\host\\share\\tool.exe",
            "/Applications/Calculator.app",
            "javascript:alert(1)",
            "ms-msdt:/id",
            "sqlly://connect",
            " file:///etc/passwd",
            "https:evil",
            "#anchor",
            "",
        ] {
            assert!(!may_open(url), "{url}");
        }
    }

    /// Every Markdown view goes through this file.
    #[test]
    fn no_other_file_renders_markdown_itself() {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut folders = vec![source];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && !path.ends_with("markdown_text.rs")
                {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let direct = text
                        .lines()
                        .filter(|line| !line.trim_start().starts_with("//"))
                        .any(|line| line.contains("TextView::markdown("));
                    assert!(!direct, "{}", path.display());
                }
            }
        }
    }
}
