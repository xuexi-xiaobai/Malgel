//! The document being edited: where it lives and how it is read and written.

use std::{
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

/// Line ending convention detected when a file is opened, restored on save.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LineEnding {
    #[default]
    Lf,
    CrLf,
}

impl LineEnding {
    pub fn detect(text: &str) -> Self {
        match text.find('\n') {
            Some(ix) if ix > 0 && text.as_bytes()[ix - 1] == b'\r' => LineEnding::CrLf,
            _ => LineEnding::Lf,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LineEnding::Lf => "LF",
            LineEnding::CrLf => "CRLF",
        }
    }
}

/// Text read from disk, normalized to `\n` line endings for editing.
pub struct LoadedText {
    pub text: String,
    pub line_ending: LineEnding,
}

/// Read a UTF-8 text file. A byte-order mark is dropped.
pub fn load(path: &Path) -> io::Result<LoadedText> {
    let bytes = fs::read(path)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, tr!("error.utf8").to_string()))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let line_ending = LineEnding::detect(text);
    let text = match line_ending {
        LineEnding::CrLf => text.replace("\r\n", "\n"),
        LineEnding::Lf => text.to_string(),
    };
    Ok(LoadedText { text, line_ending })
}

/// Atomically write to `path` via a sibling temp file populated by `write`.
///
/// The temp file is buffered, flushed, synced, given the target's existing
/// permissions (if any), and renamed over `path`. On error it is removed.
pub fn save_with(
    path: &Path,
    write: impl FnOnce(&mut io::BufWriter<fs::File>) -> io::Result<()>,
) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Missing file name."))?;
    let temp = dir.join(format!(
        ".{}.malgel-{}.tmp",
        file_name.to_string_lossy(),
        std::process::id()
    ));

    let result = (|| {
        let mut writer = io::BufWriter::new(fs::File::create(&temp)?);
        write(&mut writer)?;
        writer.flush()?;
        let inner = writer
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        inner.sync_all()?;
        drop(inner);
        // Keep the permissions of the file being replaced.
        if let Ok(metadata) = fs::metadata(path) {
            fs::set_permissions(&temp, metadata.permissions())?;
        }
        fs::rename(&temp, path)
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Write `text` to `path` atomically: a temporary sibling file is written and
/// flushed, then renamed over the target, so a crash never leaves a
/// half-written document behind.
pub fn save(path: &Path, text: &str, line_ending: LineEnding) -> io::Result<()> {
    save_with(path, |writer| match line_ending {
        LineEnding::Lf => writer.write_all(text.as_bytes()),
        LineEnding::CrLf => {
            let mut lines = text.split('\n');
            if let Some(first) = lines.next() {
                writer.write_all(first.as_bytes())?;
                for line in lines {
                    writer.write_all(b"\r\n")?;
                    writer.write_all(line.as_bytes())?;
                }
            }
            Ok(())
        }
    })
}

/// Whether `path` looks like a Markdown document.
pub fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "mdown" | "mkd" | "mkdn" | "mdx" | "txt"
            )
        })
}

/// The name shown for a document in the title bar and dialogs.
pub fn display_name(path: Option<&PathBuf>) -> String {
    path.and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| tr!("doc.untitled").to_string())
}

/// Strip Windows verbatim path prefixes (`\\?\`, `\\?\UNC\`) so shell APIs
/// accept canonicalized paths.
fn strip_windows_verbatim(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix(r"\\?\")?;
    if let Some(prefix) = rest.get(..4)
        && prefix.eq_ignore_ascii_case(r"UNC\")
    {
        Some(format!(r"\\{}", &rest[4..]))
    } else {
        Some(rest.to_string())
    }
}

/// Return a shell-friendly path for revealing in the OS file manager.
///
/// On Windows, `Path::canonicalize()` adds a `\\?\` verbatim prefix that
/// `SHGetDesktopFolder()->ParseDisplayName` rejects silently.
pub fn clean_reveal_path(path: &Path) -> PathBuf {
    #[cfg(target_os = "windows")]
    if let Some(raw) = path.to_str()
        && let Some(stripped) = strip_windows_verbatim(raw)
    {
        return PathBuf::from(stripped);
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_line_endings() {
        assert_eq!(LineEnding::detect("a\r\nb"), LineEnding::CrLf);
        assert_eq!(LineEnding::detect("a\nb\r\n"), LineEnding::Lf);
        assert_eq!(LineEnding::detect("no newline"), LineEnding::Lf);
    }

    #[test]
    fn round_trips_crlf_and_bom() {
        let dir = std::env::temp_dir().join(format!("malgel-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("doc.md");
        fs::write(&path, "\u{feff}# Title\r\n\r\nBody\r\n").unwrap();

        let loaded = load(&path).unwrap();
        assert_eq!(loaded.text, "# Title\n\nBody\n");
        assert_eq!(loaded.line_ending, LineEnding::CrLf);

        save(&path, "# Title\n\nEdited\n", loaded.line_ending).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# Title\r\n\r\nEdited\r\n"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn streams_crlf_edge_cases() {
        let dir = std::env::temp_dir().join(format!("malgel-crlf-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("edge.md");
        for input in ["", "a", "a\n", "\n\n", "a\nb\nc", "a\r\nb"] {
            save(&path, input, LineEnding::CrLf).unwrap();
            assert_eq!(
                fs::read(&path).unwrap(),
                input.replace('\n', "\r\n").as_bytes()
            );
        }
        save(&path, "a\nb\n", LineEnding::Lf).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"a\nb\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recognizes_markdown_extensions() {
        assert!(is_markdown_path(Path::new("README.md")));
        assert!(is_markdown_path(Path::new("notes.MARKDOWN")));
        assert!(!is_markdown_path(Path::new("image.png")));
        assert_eq!(display_name(None), "Untitled");
    }

    #[test]
    fn strips_windows_verbatim_prefix() {
        assert_eq!(
            strip_windows_verbatim(r"\\?\D:\a\b.md"),
            Some(r"D:\a\b.md".to_string())
        );
        assert_eq!(
            strip_windows_verbatim(r"\\?\UNC\srv\share\c.md"),
            Some(r"\\srv\share\c.md".to_string())
        );
        assert_eq!(strip_windows_verbatim(r"D:\a\b.md"), None);
    }
}
