use std::{
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use kiri_core::{CandidateInput, ProviderEvent};
use tokio::{
    io::{self, AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
    sync::mpsc,
};

pub(crate) fn spawn(cwd: PathBuf, input: mpsc::Sender<ProviderEvent>) {
    tokio::spawn(async move {
        tokio::select! {
            biased;
            // Dropping discovery also kills an in-flight child, even if it
            // has not produced any output yet.
            () = input.closed() => {},
            result = discover(&cwd, &input) => {
                if let Err(error) = result {
                    let _ = input.send(ProviderEvent::Error(format!("{error:#}"))).await;
                }
            }
        }
    });
}

fn git(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

fn check_status(subcommand: &str, cwd: &Path, status: ExitStatus, stderr: &[u8]) -> Result<()> {
    if !status.success() {
        bail!(
            "git {subcommand} in {} failed ({status}): {}",
            cwd.display(),
            String::from_utf8_lossy(stderr).trim()
        );
    }
    Ok(())
}

fn git_path(bytes: &[u8]) -> Result<&Path> {
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(bytes)
    };
    #[cfg(not(unix))]
    let path = std::str::from_utf8(bytes).context("Git returned a path that is not UTF-8")?;
    Ok(Path::new(path))
}

async fn discover(cwd: &Path, input: &mpsc::Sender<ProviderEvent>) -> Result<()> {
    let output = git(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .await
        .with_context(|| format!("running git rev-parse in {}", cwd.display()))?;
    check_status("rev-parse", cwd, output.status, &output.stderr)?;
    // Remove only Git's line ending: trailing whitespace and embedded
    // newlines can be part of the directory name.
    let root = output
        .stdout
        .strip_suffix(b"\n")
        .context("git rev-parse did not return a worktree root")?;
    #[cfg(windows)]
    let root = root.strip_suffix(b"\r").unwrap_or(root);
    let root = git_path(root)?;
    ensure!(
        root.is_absolute(),
        "git rev-parse did not return an absolute worktree root"
    );

    let mut child = git(root)
        .args(["ls-files", "--cached", "--deduplicate", "-z"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting git ls-files in {}", root.display()))?;
    let stdout = child.stdout.take().expect("piped git stdout");
    let mut stderr = child.stderr.take().expect("piped git stderr");
    let candidates = async {
        let mut stdout = BufReader::new(stdout);
        let mut entry = Vec::new();
        let prefix_capacity = root.as_os_str().len() + 1;
        while stdout
            .read_until(0, &mut entry)
            .await
            .context("reading git ls-files output")?
            != 0
        {
            let relative = entry
                .strip_suffix(b"\0")
                .context("incomplete git ls-files record")?;
            let mut value = PathBuf::with_capacity(prefix_capacity + relative.len());
            value.push(root);
            value.push(git_path(relative)?);
            let text = String::from_utf8_lossy(relative);
            let candidate = CandidateInput::new(text, value.into_os_string().into_encoded_bytes());
            entry.clear();
            if input
                .send(ProviderEvent::Candidate(candidate))
                .await
                .is_err()
            {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let status = async {
        // Drain stderr alongside stdout so either pipe can make progress.
        let mut diagnostics = Vec::new();
        (&mut stderr)
            .take(8192)
            .read_to_end(&mut diagnostics)
            .await
            .context("reading git ls-files diagnostics")?;
        io::copy(&mut stderr, &mut io::sink())
            .await
            .context("draining git ls-files diagnostics")?;
        let status = child.wait().await.context("waiting for git ls-files")?;
        check_status("ls-files", root, status, &diagnostics)
    };
    tokio::try_join!(candidates, status)?;
    Ok(())
}
