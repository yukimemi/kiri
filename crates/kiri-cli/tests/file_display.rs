use anyhow::{Context, Result, bail};
use kiri_core::MatcherMode;
use kiri_protocol::{
    FileOptions, Item, Request, SearchOptions, Source, VERSION, read_frame, write_frame,
};
use serde::Deserialize;
use std::{fs, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

const NAME_FORMAT: &str = "{{ path | path_file_name }}";

fn write_config(path: &Path, formats: &[(&str, &str)]) -> Result<()> {
    let mut config = String::from("[history]\nenabled = false\n[update]\nmode = 'off'\n");
    for (picker, format) in formats {
        config.push_str(&format!(
            "[pickers.{picker}]\ndisplay_format = '''{{% raw %}}{format}{{% endraw %}}'''\n"
        ));
    }
    fs::write(path, config)?;
    Ok(())
}

fn kiri(config: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kiri"));
    command.arg("--config").arg(config).kill_on_drop(true);
    command
}

#[tokio::test]
async fn files_filter_matches_hidden_directory_text_and_prints_absolute_value() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    write_config(&config, &[("files", NAME_FORMAT)])?;
    let root = work.path().join("root");
    let folder = root.join("parent-only");
    fs::create_dir_all(&folder)?;
    let file = folder.join("report.txt");
    fs::write(&file, "")?;
    fs::write(root.join("report.txt"), "")?;

    let output = kiri(&config)
        .arg("files")
        .arg(&root)
        .args(["--matcher", "exact", "--filter", "parent-only", "--print0"])
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout.strip_suffix(b"\0"),
        Some(file.as_os_str().as_encoded_bytes())
    );
    Ok(())
}

#[tokio::test]
async fn files_filter_reports_invalid_display_template() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    write_config(&config, &[("files", "{{ path | missing_display_filter }}")])?;
    fs::write(work.path().join("report.txt"), "")?;

    let output = kiri(&config)
        .arg("files")
        .arg(work.path())
        .args(["--filter", "", "--matcher", "exact"])
        .output()
        .await?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("pickers.files.display_format"), "{error}");
    assert!(error.contains("missing_display_filter"), "{error}");
    Ok(())
}

#[tokio::test]
async fn grep_formats_the_worker_label_without_changing_location_or_cli_output() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    write_config(
        &config,
        &[
            ("files", NAME_FORMAT),
            ("grep", "{{ text }} @ {{ path }} [{{ line }},{{ column }}]"),
        ],
    )?;
    let root = work.path().join("root");
    let relative = Path::new("nested").join("report.txt");
    fs::create_dir_all(root.join("nested"))?;
    let file = root.join(&relative);
    fs::write(&file, "no match\n  é: needle\n")?;

    let mut worker = Worker::start(&config).await?;
    let hit = worker.open_hit(grep_source(&root), "needle").await?;
    assert_eq!(
        hit.text,
        format!("é: needle @ {} [2,7]", relative.display())
    );
    assert_eq!((hit.line, hit.column), (Some(2), Some(7)));
    assert_eq!(Path::new(&hit.value), file.as_path());
    worker.shutdown(3).await?;

    let grep = kiri(&config)
        .arg("grep")
        .arg(&root)
        .args(["--matcher", "exact", "--filter", "needle", "--print0"])
        .output()
        .await?;
    assert!(
        grep.status.success(),
        "{}",
        String::from_utf8_lossy(&grep.stderr)
    );
    let mut expected = file.as_os_str().as_encoded_bytes().to_vec();
    expected.extend_from_slice(":2:7:é: needle\0".as_bytes());
    assert_eq!(grep.stdout, expected);
    Ok(())
}

#[tokio::test]
async fn stdin_filter_matches_original_text_and_prints_original_bytes() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    write_config(&config, &[("stdin", "replacement label")])?;

    let mut stdin = kiri(&config)
        .args([
            "--filter",
            "needle",
            "--matcher",
            "exact",
            "--read0",
            "--print0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    stdin
        .stdin
        .take()
        .context("picker stdin")?
        .write_all(b"irrelevant\0prefix\nneedle\xff\0also irrelevant\0")
        .await?;
    let stdin = stdin.wait_with_output().await?;
    assert!(
        stdin.status.success(),
        "{}",
        String::from_utf8_lossy(&stdin.stderr)
    );
    assert_eq!(stdin.stdout, b"prefix\nneedle\xff\0");
    Ok(())
}

#[tokio::test]
async fn worker_items_match_original_text_and_return_the_opaque_action() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    write_config(
        &config,
        &[(
            "items",
            r#"{% if text == "source-only needle" %}visible item{% else %}other item{% endif %}"#,
        )],
    )?;
    let value = "{\"command\":\"開く\"}\0tail";
    let mut worker = Worker::start(&config).await?;
    let hit = worker
        .open_hit(
            Source::Items {
                items: vec![
                    Item {
                        text: "source-only needle".into(),
                        value: value.into(),
                    },
                    Item {
                        text: "unrelated item".into(),
                        value: "needle".into(),
                    },
                ],
            },
            "needle",
        )
        .await?;
    assert_eq!(hit.text, "visible item");
    assert_eq!(hit.value, value);
    assert_eq!((hit.line, hit.column), (None, None));
    worker.shutdown(3).await
}

#[tokio::test]
async fn worker_git_files_use_their_own_format_and_return_the_tracked_path() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    write_config(
        &config,
        &[
            ("files", NAME_FORMAT),
            ("items", "item: {{ text }}"),
            ("git_files", "tracked: {{ path }}"),
        ],
    )?;
    let root = work.path().join("repo");
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join("src/report.txt"), "")?;
    fs::write(root.join("report.txt"), "")?;
    for args in [
        &["init", "--quiet", "--template="][..],
        &["add", "--force", "--", "src/report.txt"],
    ] {
        let output = Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .await?;
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let mut worker = Worker::start(&config).await?;
    let hit = worker
        .open_hit(
            Source::GitFiles {
                root: root.join("src").to_string_lossy().into_owned(),
            },
            "report.txt",
        )
        .await?;
    assert_eq!(hit.text, "tracked: src/report.txt");
    assert!(Path::new(&hit.value).is_absolute());
    assert_eq!(
        fs::canonicalize(&hit.value)?,
        root.join("src/report.txt").canonicalize()?
    );
    worker.shutdown(3).await
}

fn files_source(root: &Path) -> Source {
    Source::Files {
        root: root.to_string_lossy().into_owned(),
        options: FileOptions::default(),
    }
}

fn grep_source(root: &Path) -> Source {
    Source::Grep {
        root: root.to_string_lossy().into_owned(),
        options: FileOptions::default(),
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Reply {
    Snapshot {
        revision: u64,
        snapshot: Snapshot,
    },
    Preview {
        request_id: u64,
        preview: PreviewReply,
    },
    Error {
        message: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Snapshot {
    discovering: bool,
    matching: bool,
    results: Vec<Hit>,
    error: Option<String>,
    warning: Option<String>,
}

#[derive(Deserialize)]
struct Hit {
    id: u64,
    text: String,
    value: String,
    ranges: Vec<(usize, usize)>,
    line: Option<u32>,
    column: Option<u32>,
}

#[derive(Deserialize)]
struct PreviewReply {
    path: String,
    lines: Vec<String>,
}

struct Worker {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
}

impl Worker {
    async fn start(config: &Path) -> Result<Self> {
        let mut child = kiri(config)
            .args(["serve", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut worker = Self {
            input: child.stdin.take().context("worker stdin")?,
            output: child.stdout.take().context("worker stdout")?,
            child,
        };
        worker
            .send(Request::Hello {
                request_id: 1,
                version: VERSION,
            })
            .await?;
        Ok(worker)
    }

    async fn send(&mut self, request: Request) -> Result<()> {
        write_frame(&mut self.input, &request).await
    }

    async fn read_reply(&mut self) -> Result<Reply> {
        let reply = read_frame(&mut self.output)
            .await?
            .context("worker closed stdout")?;
        if let Reply::Error { message } = &reply {
            bail!("worker error: {message}");
        }
        Ok(reply)
    }

    async fn open_hit(&mut self, source: Source, query: &str) -> Result<Hit> {
        self.open(source, query).await?;
        self.settled_hit(0).await
    }

    async fn open(&mut self, source: Source, query: &str) -> Result<()> {
        self.send(Request::Open {
            request_id: 2,
            session_id: 1,
            revision: 0,
            query: query.into(),
            source,
            options: SearchOptions {
                matcher: Some(MatcherMode::Exact),
                ..Default::default()
            },
        })
        .await
    }

    async fn settled_hit(&mut self, expected_revision: u64) -> Result<Hit> {
        let snapshot = self.settled_snapshot(expected_revision).await?;
        assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
        assert!(snapshot.warning.is_none(), "{:?}", snapshot.warning);
        assert_eq!(snapshot.results.len(), 1);
        snapshot.results.into_iter().next().context("expected hit")
    }

    async fn settled_snapshot(&mut self, expected_revision: u64) -> Result<Snapshot> {
        timeout(Duration::from_secs(5), async {
            loop {
                if let Reply::Snapshot { revision, snapshot } = self.read_reply().await?
                    && revision == expected_revision
                    && !snapshot.discovering
                    && !snapshot.matching
                {
                    return Ok(snapshot);
                }
            }
        })
        .await?
    }

    async fn shutdown(mut self, request_id: u64) -> Result<()> {
        self.send(Request::Shutdown { request_id }).await?;
        assert!(
            timeout(Duration::from_secs(5), self.child.wait())
                .await??
                .success()
        );
        Ok(())
    }
}

#[tokio::test]
async fn worker_files_display_failure_keeps_snapshot_eligible_for_resume() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    write_config(&config, &[("files", "{{ missing }}")])?;
    let root = work.path().join("root");
    fs::create_dir(&root)?;
    let file = root.join("report.txt");
    fs::write(&file, "")?;

    let mut worker = Worker::start(&config).await?;
    worker.open(files_source(&root), "report").await?;
    let snapshot = worker.settled_snapshot(0).await?;
    assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
    assert!(
        snapshot
            .warning
            .as_deref()
            .is_some_and(|message| message.contains("missing")),
        "{:?}",
        snapshot.warning
    );
    let [hit] = snapshot.results.as_slice() else {
        panic!("expected the selectable fallback result");
    };
    assert_eq!(hit.text, "report.txt");
    assert_eq!(Path::new(&hit.value), file);
    worker.shutdown(3).await
}

#[tokio::test]
async fn worker_files_display_remaps_highlights_and_preserves_preview_path() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    write_config(&config, &[("files", NAME_FORMAT)])?;
    let root = work.path().join("root");
    let relative = Path::new("parent-only").join("資料.txt");
    fs::create_dir_all(root.join("parent-only"))?;
    let file = root.join(&relative);
    fs::write(&file, "preview content\n")?;

    let default_config = work.path().join("default.toml");
    write_config(&default_config, &[])?;
    let mut default_worker = Worker::start(&default_config).await?;
    let default_hit = default_worker
        .open_hit(files_source(&root), "parent-only")
        .await?;
    assert_eq!(default_hit.text, relative.to_string_lossy());
    assert_eq!(default_hit.ranges, [(0, "parent-only".len())]);
    assert_eq!(Path::new(&default_hit.value), file.as_path());
    default_worker.shutdown(3).await?;

    let mut worker = Worker::start(&config).await?;
    let hit = worker.open_hit(files_source(&root), "parent-only").await?;
    assert_eq!(hit.text, "資料.txt");
    assert_eq!(Path::new(&hit.value), file.as_path());
    assert!(hit.ranges.is_empty());

    worker
        .send(Request::Query {
            request_id: 3,
            session_id: 1,
            revision: 1,
            query: "料".into(),
        })
        .await?;
    let updated = worker.settled_hit(1).await?;
    assert_eq!(updated.id, hit.id);
    assert_eq!(updated.ranges, [("資".len(), "資料".len())]);
    assert_eq!(Path::new(&updated.value), file.as_path());

    worker
        .send(Request::Preview {
            request_id: 4,
            session_id: 1,
            path: updated.value,
            line: None,
            before: None,
            after: None,
        })
        .await?;
    timeout(Duration::from_secs(5), async {
        loop {
            if let Reply::Preview {
                request_id: 4,
                preview,
            } = worker.read_reply().await?
            {
                assert_eq!(Path::new(&preview.path), file.as_path());
                assert_eq!(preview.lines, ["preview content"]);
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    worker.shutdown(5).await
}
