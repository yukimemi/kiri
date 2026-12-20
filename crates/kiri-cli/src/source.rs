#[cfg(not(unix))]
use std::{fs::File, io::BufRead};
use std::{
    io,
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, bail, ensure};
use kiri_core::{CandidateInput, ProviderEvent};
use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::Command,
    sync::mpsc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuiltinSource {
    Files,
    Grep,
    GitFiles,
    Stdin,
}

impl BuiltinSource {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "files" => Self::Files,
            "grep" => Self::Grep,
            "git_files" => Self::GitFiles,
            "stdin" => Self::Stdin,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum SourceConfig {
    PathList { file: PathBuf },
    Command { argv: Vec<String> },
}

impl SourceConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::PathList { file } => {
                ensure!(!file.as_os_str().is_empty(), "file must not be empty");
            }
            Self::Command { argv } => {
                ensure!(
                    argv.first().is_some_and(|program| !program.is_empty()),
                    "argv must start with a nonempty executable"
                );
            }
        }
        Ok(())
    }

    pub(crate) fn spawn(&self, root: PathBuf, input: mpsc::Sender<ProviderEvent>) {
        let source = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = input.closed() => {},
                result = source.discover(root, &input) => {
                    if let Err(error) = result {
                        let _ = input.send(ProviderEvent::Error(format!("{error:#}"))).await;
                    }
                }
            }
        });
    }

    async fn discover(self, root: PathBuf, input: &mpsc::Sender<ProviderEvent>) -> Result<()> {
        let root = if root.is_absolute() {
            root
        } else {
            std::path::absolute(&root)
                .with_context(|| format!("resolving source root {}", root.display()))?
        };
        match self {
            Self::PathList { file } => {
                let file = crate::config::expand_home(&file)?;
                let file = normalize_path(&root, &file)
                    .with_context(|| format!("resolving path list {}", file.display()))?;
                #[cfg(unix)]
                {
                    run_path_list(&root, file, input).await
                }
                #[cfg(not(unix))]
                {
                    spawn_path_list(root, file, input.clone())
                }
            }
            Self::Command { argv } => run_command(&root, &argv, input).await,
        }
    }
}

#[cfg(unix)]
async fn run_path_list(
    root: &Path,
    file: PathBuf,
    input: &mpsc::Sender<ProviderEvent>,
) -> Result<()> {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    let origin = format!("path list {}", file.display());
    // Open nonblocking before checking the descriptor's type: even if the
    // path is replaced with a FIFO, open cannot wait for a writer.
    let (file, is_fifo) = tokio::task::spawn_blocking(move || {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(file)?;
        let is_fifo = file.metadata()?.file_type().is_fifo();
        Ok::<_, io::Error>((file, is_fifo))
    })
    .await?
    .with_context(|| format!("opening {origin}"))?;
    if is_fifo {
        let reader = tokio::net::unix::pipe::Receiver::from_file(file)
            .with_context(|| format!("registering {origin}"))?;
        stream(reader, &origin, input, |line| path_list_item(root, line)).await
    } else {
        let reader = tokio::fs::File::from_std(file);
        stream(reader, &origin, input, |line| path_list_item(root, line)).await
    }
}

#[cfg(not(unix))]
fn spawn_path_list(root: PathBuf, file: PathBuf, input: mpsc::Sender<ProviderEvent>) -> Result<()> {
    // A blocked file read must not hold up runtime shutdown.
    std::thread::Builder::new()
        .name("kiri-path-list".into())
        .spawn(move || {
            if let Err(error) = read_path_list(&root, &file, &input) {
                let _ = input.blocking_send(ProviderEvent::Error(format!("{error:#}")));
            }
        })
        .context("starting path list reader")?;
    Ok(())
}

#[cfg(not(unix))]
fn read_path_list(root: &Path, file: &Path, input: &mpsc::Sender<ProviderEvent>) -> Result<()> {
    if input.is_closed() {
        return Ok(());
    }
    let origin = format!("path list {}", file.display());
    let file = File::open(file).with_context(|| format!("opening {origin}"))?;
    let mut reader = io::BufReader::new(file);
    let mut buffer = Vec::new();
    for number in 1.. {
        if input.is_closed() {
            break;
        }
        buffer.clear();
        if reader
            .read_until(b'\n', &mut buffer)
            .with_context(|| format!("reading {origin} at line {number}"))?
            == 0
        {
            break;
        }
        if let Some(candidate) = path_list_item(root, record(&buffer))
            .with_context(|| format!("{origin}, line {number}"))?
            && input
                .blocking_send(ProviderEvent::Candidate(candidate))
                .is_err()
        {
            break;
        }
    }
    Ok(())
}

fn path_list_item(root: &Path, line: &[u8]) -> Result<Option<CandidateInput>> {
    if line.is_empty() {
        return Ok(None);
    }
    file_candidate(root, native_path(line)?, None).map(Some)
}

fn record(buffer: &[u8]) -> &[u8] {
    buffer
        .strip_suffix(b"\n")
        .map_or(buffer, |line| line.strip_suffix(b"\r").unwrap_or(line))
}

/// Resolve a path without requiring the target to exist or following symlinks.
fn normalize_path(root: &Path, path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let path = root.join(path);
    if path.is_absolute() {
        Ok(path)
    } else {
        // A drive-relative Windows path can replace the root without
        // becoming absolute. Do not resolve it against a different cwd.
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must be absolute or relative to the source root",
        ))
    }
}

fn native_path(bytes: &[u8]) -> Result<&Path> {
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(bytes)
    };
    #[cfg(not(unix))]
    let path = std::str::from_utf8(bytes).context("path is not UTF-8")?;
    Ok(Path::new(path))
}

fn file_candidate(root: &Path, path: &Path, text: Option<String>) -> Result<CandidateInput> {
    let bytes = path.as_os_str().as_encoded_bytes();
    ensure!(!bytes.is_empty(), "path must not be empty");
    ensure!(!bytes.contains(&0), "path contains a NUL byte");
    let value = normalize_path(root, path)?
        .into_os_string()
        .into_encoded_bytes();
    let mut candidate = CandidateInput::new(
        text.unwrap_or_else(|| path.to_string_lossy().into_owned()),
        value,
    );
    candidate.file_target = true;
    Ok(candidate)
}

#[derive(Deserialize)]
struct CommandItem {
    text: Option<String>,
    path: Option<PathBuf>,
}

fn command_item(root: &Path, line: &[u8]) -> Result<CandidateInput> {
    ensure!(
        line.trim_ascii_start().starts_with(b"{"),
        "JSON Lines record must be an object"
    );
    let item: CommandItem = serde_json::from_slice(line).context("invalid JSON Lines record")?;
    if let Some(path) = item.path {
        file_candidate(root, &path, item.text)
    } else {
        let text = item.text.context("record without a path must have text")?;
        let value = text.as_bytes().to_vec();
        Ok(CandidateInput::new(text, value))
    }
}

async fn stream(
    reader: impl AsyncRead + Unpin,
    origin: &str,
    input: &mpsc::Sender<ProviderEvent>,
    mut parse: impl FnMut(&[u8]) -> Result<Option<CandidateInput>>,
) -> Result<()> {
    let mut reader = BufReader::new(reader);
    let mut buffer = Vec::new();
    let mut number = 0;
    loop {
        number += 1;
        buffer.clear();
        if reader
            .read_until(b'\n', &mut buffer)
            .await
            .with_context(|| format!("reading {origin} at line {number}"))?
            == 0
        {
            return Ok(());
        }
        if let Some(candidate) =
            parse(record(&buffer)).with_context(|| format!("{origin}, line {number}"))?
            && input
                .send(ProviderEvent::Candidate(candidate))
                .await
                .is_err()
        {
            return Ok(());
        }
    }
}

async fn run_command(
    root: &Path,
    argv: &[String],
    input: &mpsc::Sender<ProviderEvent>,
) -> Result<()> {
    let program = Path::new(&argv[0]);
    let origin = format!("command {:?} in {}", argv[0], root.display());
    // Windows' process API implicitly runs batch files through cmd.exe.
    #[cfg(windows)]
    if program
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
    {
        bail!("{origin}: batch files require an explicit command interpreter");
    }
    let mut command = if program.file_name() == Some(program.as_os_str()) {
        Command::new(program)
    } else {
        Command::new(normalize_path(root, program).with_context(|| format!("resolving {origin}"))?)
    };
    let mut child = command
        .args(&argv[1..])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {origin}"))?;
    let stdout = child.stdout.take().expect("piped source stdout");
    let mut stderr = child.stderr.take().expect("piped source stderr");
    let candidates = stream(stdout, &origin, input, |line| {
        command_item(root, line).map(Some)
    });
    let status = async {
        // Read both pipes concurrently, but bound retained diagnostics.
        let mut diagnostics = Vec::new();
        (&mut stderr)
            .take(8192)
            .read_to_end(&mut diagnostics)
            .await
            .with_context(|| format!("reading stderr from {origin}"))?;
        tokio::io::copy(&mut stderr, &mut tokio::io::sink())
            .await
            .with_context(|| format!("draining stderr from {origin}"))?;
        let status = child
            .wait()
            .await
            .with_context(|| format!("waiting for {origin}"))?;
        if !status.success() {
            let diagnostics = String::from_utf8_lossy(&diagnostics);
            let diagnostics = diagnostics.trim();
            if diagnostics.is_empty() {
                bail!("{origin} failed ({status})");
            }
            bail!("{origin} failed ({status}): {diagnostics}");
        }
        Ok(())
    };
    tokio::try_join!(candidates, status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn path_lists_keep_whitespace_and_report_the_bad_line() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("paths"),
            b" dir/a.txt \r\n\ninvalid\x00path\n",
        )
        .unwrap();
        let (input, mut events) = mpsc::channel(2);
        SourceConfig::PathList {
            file: "paths".into(),
        }
        .spawn(root.path().into(), input);
        let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            (events.recv().await, events.recv().await)
        })
        .await
        .unwrap();
        let Some(ProviderEvent::Candidate(first)) = first else {
            panic!("expected a path-list candidate, got {first:?}");
        };
        assert_eq!(first.text, " dir/a.txt ");
        assert_eq!(
            first.value.as_slice(),
            root.path()
                .join(" dir/a.txt ")
                .as_os_str()
                .as_encoded_bytes()
        );
        assert!(first.file_target);
        let Some(ProviderEvent::Error(error)) = second else {
            panic!("expected a line error, got {second:?}");
        };
        assert!(error.contains("line 3") && error.contains("NUL"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn native_path_actions_preserve_non_utf8_bytes() {
        let bytes = b"dir/\xff.txt";
        let item = file_candidate(Path::new("/root"), native_path(bytes).unwrap(), None).unwrap();
        assert_eq!(item.value.as_slice(), b"/root/dir/\xff.txt");
    }

    #[tokio::test]
    async fn command_stream_distinguishes_actions_and_reports_records_without_either_field() {
        let root = tempfile::tempdir().unwrap();
        let (input, mut events) = mpsc::channel(3);
        let records =
            b"{\"text\":\"opaque/a.txt\"}\n{\"text\":\"a label\",\"path\":\"real/a.txt\"}\n{}";
        let result = stream(records.as_slice(), "test source", &input, |line| {
            command_item(root.path(), line).map(Some)
        })
        .await;
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains("line 3") && error.contains("must have text"),
            "{error}"
        );
        let ProviderEvent::Candidate(plain) = events.try_recv().unwrap() else {
            panic!("expected a plain candidate");
        };
        assert!(!plain.file_target);
        assert_eq!(plain.value.as_slice(), b"opaque/a.txt");
        let ProviderEvent::Candidate(file) = events.try_recv().unwrap() else {
            panic!("expected a file candidate");
        };
        assert!(file.file_target);
        assert_eq!(file.text, "a label");
        assert_eq!(
            file.value.as_slice(),
            root.path()
                .join("real/a.txt")
                .as_os_str()
                .as_encoded_bytes()
        );

        let error = command_item(root.path(), br#"["label", "file"]"#).unwrap_err();
        assert!(error.to_string().contains("must be an object"), "{error}");
    }
}
