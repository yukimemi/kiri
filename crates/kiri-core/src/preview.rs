//! Bounded file previews. Reads only the requested window and never loads a
//! whole file: binary files and files too large to reach the window are
//! reported instead of read.

use serde::Serialize;
use std::{
    fs::OpenOptions,
    io::{BufRead, BufReader, Read, Seek},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone)]
pub struct PreviewOptions {
    /// 1-based line to center the window on; `None` previews from the top.
    pub line: Option<u32>,
    pub before: usize,
    pub after: usize,
    /// Longer lines are cut (on a character boundary) and end with `…`.
    pub max_line_bytes: usize,
    /// Give up when the window starts beyond this many bytes into the file.
    pub max_scan_bytes: u64,
}

impl Default for PreviewOptions {
    fn default() -> Self {
        Self {
            line: None,
            before: 10,
            after: 30,
            max_line_bytes: 500,
            max_scan_bytes: 8 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Preview {
    pub path: String,
    /// 1-based number of `lines[0]`.
    pub start_line: u32,
    pub lines: Vec<String>,
    /// 1-based line to highlight, when it is inside the window.
    pub focus: Option<u32>,
    /// More file content follows the window.
    pub truncated: bool,
    pub binary: bool,
    pub error: Option<String>,
}

/// Run `preview_blocking` on a blocking thread.
pub async fn preview(path: PathBuf, options: PreviewOptions) -> Preview {
    let fallback = path.to_string_lossy().into_owned();
    tokio::task::spawn_blocking(move || preview_blocking(&path, &options))
        .await
        .unwrap_or_else(|error| failed(fallback, error.to_string()))
}

fn failed(path: String, error: String) -> Preview {
    Preview {
        path,
        start_line: 1,
        error: Some(error),
        ..Default::default()
    }
}

pub fn preview_blocking(path: &Path, options: &PreviewOptions) -> Preview {
    let display = path.to_string_lossy().into_owned();
    match read(path, options) {
        Ok(preview) => Preview {
            path: display,
            ..preview
        },
        Err(error) => failed(display, error.to_string()),
    }
}

fn read(path: &Path, options: &PreviewOptions) -> std::io::Result<Preview> {
    let mut open = OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A FIFO without a writer would block before we can check its type.
        open.custom_flags(libc::O_NONBLOCK);
    }
    let file = open.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut head = Vec::with_capacity(8192);
    (&file).take(8192).read_to_end(&mut head)?;
    (&file).rewind()?;
    if head.contains(&0) {
        return Ok(Preview {
            start_line: 1,
            binary: true,
            ..Default::default()
        });
    }
    let focus = options.line.filter(|line| *line > 0);
    let start = focus.map_or(1, |line| line.saturating_sub(options.before as u32).max(1));
    let end = focus.map_or(options.before + options.after + 1, |line| {
        line as usize + options.after
    });
    let mut reader = BufReader::new(file);
    let mut buffer = Vec::new();
    let mut scanned = 0u64;
    let mut number = 0usize;
    let mut lines = Vec::new();
    while number < end {
        buffer.clear();
        let read = reader.read_until(b'\n', &mut buffer)?;
        if read == 0 {
            break;
        }
        number += 1;
        scanned += read as u64;
        if number < start as usize {
            if scanned > options.max_scan_bytes {
                return Err(std::io::Error::other(
                    "file is too large to preview that line",
                ));
            }
            continue;
        }
        lines.push(decode(&buffer, options.max_line_bytes));
    }
    let truncated = number >= end && !reader.fill_buf()?.is_empty();
    Ok(Preview {
        start_line: start,
        focus: focus
            .filter(|line| *line >= start && (*line as usize) < start as usize + lines.len()),
        lines,
        truncated,
        ..Default::default()
    })
}

fn decode(bytes: &[u8], max: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_end_matches(['\r', '\n']);
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbered(count: usize) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        let body: String = (1..=count).map(|n| format!("line {n}\r\n")).collect();
        std::fs::write(file.path(), body).unwrap();
        file
    }

    #[test]
    fn window_is_centered_and_stripped() {
        let file = numbered(100);
        let preview = preview_blocking(
            file.path(),
            &PreviewOptions {
                line: Some(50),
                before: 2,
                after: 3,
                ..Default::default()
            },
        );
        assert_eq!(preview.start_line, 48);
        assert_eq!(
            preview.lines,
            [
                "line 48", "line 49", "line 50", "line 51", "line 52", "line 53"
            ]
        );
        assert_eq!(preview.focus, Some(50));
        assert!(preview.truncated && !preview.binary && preview.error.is_none());
    }

    #[test]
    fn top_of_file_and_end_of_file() {
        let file = numbered(5);
        let top = preview_blocking(
            file.path(),
            &PreviewOptions {
                before: 1,
                after: 1,
                ..Default::default()
            },
        );
        assert_eq!(top.lines, ["line 1", "line 2", "line 3"]);
        assert!(top.truncated && top.focus.is_none());
        let near_start = preview_blocking(
            file.path(),
            &PreviewOptions {
                line: Some(1),
                ..Default::default()
            },
        );
        assert_eq!(
            (
                near_start.start_line,
                near_start.focus,
                near_start.truncated
            ),
            (1, Some(1), false)
        );
        let beyond = preview_blocking(
            file.path(),
            &PreviewOptions {
                line: Some(99),
                before: 1,
                after: 1,
                ..Default::default()
            },
        );
        assert!(beyond.lines.is_empty() && beyond.focus.is_none());
    }

    #[test]
    fn binary_missing_and_oversized_inputs_are_reported() {
        let binary = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(binary.path(), b"abc\0def").unwrap();
        let preview = preview_blocking(binary.path(), &PreviewOptions::default());
        assert!(preview.binary && preview.lines.is_empty());

        let missing = preview_blocking(Path::new("definitely/missing"), &PreviewOptions::default());
        assert!(missing.error.is_some());

        let file = numbered(1000);
        let scan = preview_blocking(
            file.path(),
            &PreviewOptions {
                line: Some(900),
                before: 1,
                max_scan_bytes: 64,
                ..Default::default()
            },
        );
        assert!(scan.error.is_some() && scan.lines.is_empty());
    }

    #[test]
    fn long_and_invalid_utf8_lines_are_cut_safely() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut body = "あ".repeat(10).into_bytes();
        body.extend_from_slice(b"\n\xff ok\n");
        std::fs::write(file.path(), body).unwrap();
        let preview = preview_blocking(
            file.path(),
            &PreviewOptions {
                max_line_bytes: 7,
                ..Default::default()
            },
        );
        assert_eq!(preview.lines, ["ああ…", "\u{fffd} ok"]);
    }
}
