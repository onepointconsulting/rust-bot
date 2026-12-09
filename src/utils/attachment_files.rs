//! File-name and text helpers shared by the email tools (Gmail and IMAP) when they
//! save messages to disk or cut long bodies short.

use std::path::{Path, PathBuf};

/// `name` made safe to use as a single file name: path separators, characters that
/// Windows forbids and control characters become `_`, and leading dots are dropped.
/// An empty result becomes `attachment`.
pub fn sanitize_attachment_filename(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let sanitized = sanitized.trim().trim_start_matches('.');
    if sanitized.is_empty() {
        "attachment".to_string()
    } else {
        sanitized.to_string()
    }
}

/// A path in `dir` for `filename` (sanitised) that does not exist yet; a clash gets
/// a `-2`, `-3`, ... suffix before the extension.
pub fn unique_attachment_path(dir: &Path, filename: &str) -> PathBuf {
    let sanitized = sanitize_attachment_filename(filename);
    let candidate = dir.join(&sanitized);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(&sanitized);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment");
    let ext = path.extension().and_then(|e| e.to_str());
    for n in 2.. {
        let name = if let Some(ext) = ext {
            format!("{stem}-{n}.{ext}")
        } else {
            format!("{stem}-{n}")
        };
        let candidate = dir.join(&name);
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("exhausted attachment filename suffixes")
}

/// `text` cut to `limit` characters with a `... (truncated)` marker; `0` yields an
/// empty string.
pub fn limit_text(text: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let truncated: String = text.chars().take(limit).collect();
    format!("{truncated}... (truncated)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_attachment_filename_strips_invalid_chars() {
        assert_eq!(
            sanitize_attachment_filename("report<>:\"|?*.pdf"),
            "report_______.pdf"
        );
        assert_eq!(sanitize_attachment_filename("   "), "attachment");
    }

    #[test]
    fn sanitize_attachment_filename_blocks_path_traversal() {
        assert_eq!(
            sanitize_attachment_filename("../../etc/passwd"),
            "_.._etc_passwd"
        );
        assert_eq!(
            sanitize_attachment_filename("..\\..\\boot.ini"),
            "_.._boot.ini"
        );
        assert_eq!(sanitize_attachment_filename(".hidden"), "hidden");
    }

    #[test]
    fn unique_attachment_path_deduplicates_collisions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("report.pdf"), b"1").unwrap();
        let second = unique_attachment_path(dir.path(), "report.pdf");
        assert_eq!(
            second.file_name().unwrap().to_str().unwrap(),
            "report-2.pdf"
        );
    }

    #[test]
    fn limit_text_truncates_and_passes_short_text() {
        assert_eq!(limit_text("0123456789", 5), "01234... (truncated)");
        assert_eq!(limit_text("short", 10), "short");
        assert_eq!(limit_text("anything", 0), "");
    }
}
