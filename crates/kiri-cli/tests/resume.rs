use anyhow::{Context, Result};
use kiri_core::{CaseSensitivity, MatcherMode};
use kiri_protocol::{
    FileOptions, Request, ResumeSelection, ResumeState, SearchOptions, Source, VERSION,
};
use serde::Deserialize;
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
};

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Reply {
    Hello {
        version: u32,
        resume: bool,
    },
    Ack {
        request_id: u64,
    },
    Resume {
        request_id: u64,
        state: Option<ResumeState>,
    },
}

struct Worker(Child);

impl Worker {
    fn start(config: &Path) -> Result<Self> {
        let mut worker = Self(
            Command::new(env!("CARGO_BIN_EXE_kiri"))
                .arg("--config")
                .arg(config)
                .args(["serve", "--stdio"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?,
        );
        worker.send(&Request::Hello {
            request_id: 1,
            version: VERSION,
        })?;
        assert!(matches!(
            worker.receive()?,
            Reply::Hello {
                version: VERSION,
                resume: true
            }
        ));
        Ok(worker)
    }

    fn send(&mut self, request: &Request) -> Result<()> {
        let bytes = rmp_serde::to_vec_named(request)?;
        let stdin = self.0.stdin.as_mut().context("missing worker stdin")?;
        stdin.write_all(&(u32::try_from(bytes.len())?).to_be_bytes())?;
        stdin.write_all(&bytes)?;
        stdin.flush()?;
        Ok(())
    }

    fn receive(&mut self) -> Result<Reply> {
        let stdout = self.0.stdout.as_mut().context("missing worker stdout")?;
        let mut header = [0; 4];
        stdout.read_exact(&mut header)?;
        let mut bytes = vec![0; u32::from_be_bytes(header) as usize];
        stdout.read_exact(&mut bytes)?;
        Ok(rmp_serde::from_slice(&bytes)?)
    }

    fn stop(mut self) -> Result<()> {
        self.send(&Request::Shutdown { request_id: 9 })?;
        assert!(matches!(self.receive()?, Reply::Ack { request_id: 9 }));
        assert!(self.0.wait()?.success());
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn worker_saved_search_resumes_in_cli_and_survives_worker_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("tree");
    fs::create_dir(&root)?;
    let path = root.join(".hidden.txt");
    fs::write(&path, "needle\n")?;
    let config = dir.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "[history]\npath = {:?}\n[update]\nmode = \"off\"\n",
            dir.path().join("history.sqlite3").to_str().unwrap()
        ),
    )?;

    let mut worker = Worker::start(&config)?;
    worker.send(&Request::LoadResume { request_id: 2 })?;
    assert!(matches!(
        worker.receive()?,
        Reply::Resume {
            request_id: 2,
            state: None
        }
    ));
    worker.send(&Request::SaveResume {
        request_id: 3,
        state: ResumeState {
            source: Source::Grep {
                root: root.to_str().unwrap().into(),
                options: FileOptions {
                    hidden: Some(true),
                    respect_ignore: Some(false),
                    ..Default::default()
                },
            },
            query: "needle".into(),
            options: SearchOptions {
                matcher: Some(MatcherMode::Exact),
                case_sensitive: Some(CaseSensitivity::Ignore),
                ..Default::default()
            },
            selected: Some(ResumeSelection {
                value: path.to_str().unwrap().into(),
                line: Some(1),
                column: Some(1),
            }),
            preview: Some(false),
        },
    })?;
    worker.send(&Request::LoadResume { request_id: 4 })?;
    assert!(matches!(worker.receive()?, Reply::Ack { request_id: 3 }));
    assert!(
        matches!(worker.receive()?, Reply::Resume { request_id: 4, state: Some(state) } if state.query == "needle")
    );
    worker.stop()?;

    let result = Command::new(env!("CARGO_BIN_EXE_kiri"))
        .arg("--config")
        .arg(&config)
        .args(["resume", "--filter", "NEEDLE"])
        .current_dir(dir.path())
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let output = String::from_utf8(result.stdout)?;
    assert!(output.contains(".hidden.txt:1:1:needle"), "{output}");
    assert_eq!(output.lines().count(), 1);

    let mut worker = Worker::start(&config)?;
    worker.send(&Request::LoadResume { request_id: 5 })?;
    let Reply::Resume {
        request_id: 5,
        state: Some(state),
    } = worker.receive()?
    else {
        panic!("expected the saved interactive search");
    };
    assert_eq!(state.query, "needle");
    assert_eq!(state.selected.unwrap().line, Some(1));
    assert_eq!(state.preview, Some(false));
    worker.stop()?;
    Ok(())
}

#[test]
fn cli_resume_preserves_hidden_directory_only_search() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("tree");
    let hidden = root.join(".needle");
    fs::create_dir_all(&hidden)?;
    fs::write(root.join("needle.txt"), "")?;
    let config = dir.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "[history]\npath = {:?}\n[update]\nmode = \"off\"\n",
            dir.path().join("history.sqlite3").to_str().unwrap()
        ),
    )?;

    let mut worker = Worker::start(&config)?;
    worker.send(&Request::SaveResume {
        request_id: 2,
        state: ResumeState {
            source: Source::Files {
                root: root.to_str().unwrap().into(),
                options: FileOptions {
                    hidden: Some(true),
                    directories: true,
                    ..Default::default()
                },
            },
            query: "needle".into(),
            options: SearchOptions {
                matcher: Some(MatcherMode::Exact),
                ..Default::default()
            },
            selected: None,
            preview: None,
        },
    })?;
    assert!(matches!(worker.receive()?, Reply::Ack { request_id: 2 }));
    worker.stop()?;

    let result = Command::new(env!("CARGO_BIN_EXE_kiri"))
        .arg("--config")
        .arg(&config)
        .args(["resume", "--filter", "needle", "--print0"])
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        result.stdout.strip_suffix(b"\0"),
        Some(hidden.as_os_str().as_encoded_bytes())
    );
    Ok(())
}
