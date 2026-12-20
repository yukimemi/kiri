use anyhow::{Context, Result, bail};
use kiri_core::MatcherMode;
use kiri_protocol::{
    FileOptions, Item, NAMED_SOURCES_CAPABILITY, Request, SearchOptions, Source, VERSION,
    read_frame, write_frame,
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
async fn files_dirs_only_emit_directories_and_respect_hidden_and_ignore_rules() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    write_config(&config, &[])?;
    let root = work.path().join("root");
    for name in ["nested/child", ".hidden", "excluded/child", ".git"] {
        fs::create_dir_all(root.join(name))?;
    }
    fs::write(root.join(".ignore"), "excluded/\n")?;
    fs::write(root.join("nested/report.txt"), "")?;
    fs::write(root.join(".secret.txt"), "")?;

    for (flags, names) in [
        (&["--dirs"][..], &["nested", "nested/child"][..]),
        (
            &["--dirs", "--hidden"][..],
            &[".hidden", "nested", "nested/child"][..],
        ),
        (
            &["--hidden"][..],
            &[".ignore", ".secret.txt", "nested/report.txt"][..],
        ),
    ] {
        let output = kiri(&config)
            .arg("files")
            .arg(&root)
            .args(flags)
            .args(["--matcher", "exact", "--filter", "", "--print0"])
            .output()
            .await?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut actual: Vec<_> = output
            .stdout
            .strip_suffix(b"\0")
            .unwrap()
            .split(|&b| b == 0)
            .collect();
        let paths: Vec<_> = names
            .iter()
            .map(|name| root.join(name.replace('/', std::path::MAIN_SEPARATOR_STR)))
            .collect();
        let mut expected: Vec<_> = paths
            .iter()
            .map(|path| path.as_os_str().as_encoded_bytes())
            .collect();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected, "{flags:?}");
    }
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
async fn invalid_display_parts_are_configuration_errors() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    for (format, style, expected) in [
        (None, "accent", "display_parts requires"),
        (
            Some("{{ parts.missing }}"),
            "accent",
            "unknown display part",
        ),
        (Some("{{ parts.name | upper }}"), "accent", "direct"),
        (Some(r#"{{ parts["name"] }}"#), "accent", "direct"),
        (
            Some("{% set hidden %}{{ parts.name }}{% endset %}"),
            "accent",
            "emitted directly",
        ),
        (Some("{{ parts.name }}"), "bright", "bright"),
    ] {
        let layout = format.map_or_else(String::new, |source| {
            format!("[pickers.files]\ndisplay_format = '''{{% raw %}}{source}{{% endraw %}}'''\n")
        });
        fs::write(
            &config,
            format!(
                "{layout}[pickers.files.display_parts.name]\ntext = 'file'\nstyle = '{style}'\n"
            ),
        )?;
        let output = kiri(&config)
            .arg("files")
            .arg(work.path())
            .args(["--filter", "", "--matcher", "exact"])
            .output()
            .await?;
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(expected), "{format:?}: {error}");
    }
    Ok(())
}

#[tokio::test]
async fn worker_files_style_named_occurrences_without_changing_values_or_cli_output() -> Result<()>
{
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    fs::write(
        &config,
        r#"
[history]
enabled = false
[update]
mode = "off"
[pickers.files]
display_format = '''{% raw %}{{ "{{ parts.name }}" }} {{ path | path_file_name }} | {{ parts.dir }} — {% for n in [1, 2] %}{{ parts.name }}{% if not loop.last %} + {% endif %}{% endfor %}{% if not path %}{{ parts.unused }}{% endif %}{% endraw %}'''
[pickers.files.display_parts.name]
text = '{% raw %}{{ path | path_file_name }}{% endraw %}'
style = "accent"
[pickers.files.display_parts.dir]
text = '{% raw %}{{ path | path_parent }}{% endraw %}'
style = "muted"
[pickers.files.display_parts.unused]
text = '{% raw %}{{ missing }}{% endraw %}'
style = "accent"
"#,
    )?;
    let root = work.path().join("root");
    let name = "資料.txt";
    let folder = root.join(name);
    fs::create_dir_all(&folder)?;
    let file = folder.join(name);
    fs::write(&file, "")?;

    let mut worker = Worker::start(&config).await?;
    let hit = worker.open_hit(files_source(&root), "料").await?;
    assert_eq!(
        hit.text,
        "{{ parts.name }} 資料.txt | 資料.txt — 資料.txt + 資料.txt"
    );
    let muted = "{{ parts.name }} 資料.txt | ".len();
    let first_accent = muted + "資料.txt — ".len();
    let second_accent = first_accent + "資料.txt + ".len();
    assert_eq!(
        hit.styles,
        [
            WireStyle::new(muted, muted + name.len(), "muted"),
            WireStyle::new(first_accent, first_accent + name.len(), "accent"),
            WireStyle::new(second_accent, second_accent + name.len(), "accent"),
        ]
    );
    assert_eq!(Path::new(&hit.value), file);
    worker.shutdown(3).await?;

    let output = kiri(&config)
        .arg("files")
        .arg(&root)
        .args(["--matcher", "exact", "--filter", "料", "--print0"])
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
async fn grep_formats_the_worker_label_without_changing_location_or_cli_output() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    fs::write(
        &config,
        r#"
[history]
enabled = false
[update]
mode = "off"
[pickers.grep]
display_format = '{% raw %}{{ text }} @ {{ path }} [{{ parts.position }}]{% endraw %}'
[pickers.grep.display_parts.position]
text = '{% raw %}{{ line }},{{ column }}{% endraw %}'
style = "muted"
"#,
    )?;
    let root = work.path().join("root");
    let relative = Path::new("nested").join("report.txt");
    fs::create_dir_all(root.join("nested"))?;
    let file = root.join(&relative);
    fs::write(&file, "no match\n  é: needle\n")?;

    let mut worker = Worker::start(&config).await?;
    let hit = worker.open_hit(grep_source(&root), "needle").await?;
    let prefix = format!("é: needle @ {} [", relative.display());
    assert_eq!(hit.text, format!("{prefix}2,7]"));
    assert_eq!(
        hit.styles,
        [WireStyle::new(
            prefix.len(),
            prefix.len() + "2,7".len(),
            "muted"
        )]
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
async fn chronicle_path_list_resolves_against_root_in_input_order() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    let root = work.path().join("root");
    fs::create_dir(&root)?;
    fs::write(root.join("chronicle.txt"), "z-recent.txt\r\na-older.txt\n")?;
    for file in ["z-recent.txt", "a-older.txt"] {
        fs::write(root.join(file), "")?;
    }
    fs::write(
        &config,
        "\
[history]
enabled = false
[sources.chronicle]
kind = 'path_list'
file = 'chronicle.txt'
[pickers.chronicle.sorter]
empty_query_order = 'index:asc'
",
    )?;

    let output = kiri(&config)
        .args(["pick", "chronicle"])
        .arg(&root)
        .args(["--filter", "", "--print0"])
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut expected = Vec::new();
    for file in ["z-recent.txt", "a-older.txt"] {
        expected.extend_from_slice(root.join(file).as_os_str().as_encoded_bytes());
        expected.push(0);
    }
    assert_eq!(output.stdout, expected);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn path_list_worker_shutdown_does_not_wait_for_fifo_eof() -> Result<()> {
    use std::io::Write;

    let work = tempfile::tempdir()?;
    let root = work.path();
    let config = root.join("kiri.toml");
    let fifo = root.join("paths");
    write_path_list_config(&config)?;
    assert!(Command::new("mkfifo").arg(&fifo).status().await?.success());

    let mut worker = Worker::start(&config).await?;
    worker.open(named_source("listed", root), "").await?;
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = send.send(fs::OpenOptions::new().write(true).open(fifo));
    });
    let mut writer = timeout(Duration::from_secs(5), receive).await???;
    writer.write_all(b"seen.txt\n")?;

    timeout(Duration::from_secs(5), async {
        loop {
            if let Reply::Snapshot { snapshot, .. } = worker.read_reply().await?
                && let Some(hit) = snapshot.results.first()
            {
                assert_eq!(Path::new(&hit.value), root.join("seen.txt"));
                assert!(snapshot.discovering);
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    worker.shutdown(3).await?;
    drop(writer);
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn path_list_worker_releases_writerless_fifo_on_each_close() -> Result<()> {
    let work = tempfile::tempdir()?;
    let root = work.path();
    let config = root.join("kiri.toml");
    let fifo = root.join("paths");
    write_path_list_config(&config)?;
    assert!(Command::new("mkfifo").arg(&fifo).status().await?.success());
    let fifo = fifo.canonicalize()?;

    let mut worker = Worker::start(&config).await?;
    let pid = worker.child.id().context("worker process ID")?;
    let descriptors = format!("/proc/{pid}/fd");
    let wait_for_reader = async |expected| -> Result<()> {
        timeout(Duration::from_secs(5), async {
            loop {
                let open = fs::read_dir(&descriptors)?
                    .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
                    .any(|path| path == fifo);
                if open == expected {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .with_context(|| format!("FIFO reader should be open: {expected}"))?
    };

    for request_id in 3..6 {
        worker.open(named_source("listed", root), "").await?;
        wait_for_reader(true).await?;
        worker
            .send(Request::Close {
                request_id,
                session_id: 1,
            })
            .await?;
        timeout(Duration::from_secs(5), async {
            loop {
                if matches!(worker.read_reply().await?, Reply::Ack { request_id: id } if id == request_id) {
                    return Ok::<_, anyhow::Error>(());
                }
            }
        })
        .await??;
        wait_for_reader(false).await?;
    }
    worker.shutdown(6).await
}

#[cfg(unix)]
#[tokio::test]
async fn path_list_worker_previews_and_selects_the_original_filename_bytes() -> Result<()> {
    use kiri_protocol::WireValue;
    use std::os::unix::ffi::OsStrExt;

    let work = tempfile::tempdir()?;
    let root = work.path();
    let config = root.join("kiri.toml");
    write_path_list_config(&config)?;
    let filename = b"report-\xff.txt";
    let actual = root.join(std::ffi::OsStr::from_bytes(filename));
    // APFS can reject the filename even though the path list and worker must
    // still carry its bytes without substituting the existing lookalike.
    let original_exists = match fs::write(&actual, "original file\n") {
        Ok(()) => true,
        Err(error) if matches!(error.raw_os_error(), Some(libc::EILSEQ | libc::EINVAL)) => false,
        Err(error) => return Err(error.into()),
    };
    fs::write(root.join("report-\u{fffd}.txt"), "different file\n")?;
    fs::write(root.join("paths"), b"report-\xff.txt\n")?;

    let expected = actual.as_os_str().as_bytes();
    let output = kiri(&config)
        .args(["pick", "listed"])
        .arg(root)
        .args(["--filter", "", "--print0"])
        .output()
        .await?;
    assert!(output.status.success());
    assert_eq!(output.stdout.strip_suffix(b"\0"), Some(expected));

    let mut worker = Worker::start(&config).await?;
    worker.open(named_source("listed", root), "").await?;
    let snapshot = worker.settled_snapshot_as::<WireValue<'static>>(0).await?;
    let [hit] = snapshot.results.as_slice() else {
        bail!("expected one file");
    };
    assert_eq!(hit.text, "report-\u{fffd}.txt");
    let Some(path @ WireValue::Bytes(_)) = &hit.path else {
        bail!("expected a binary file action");
    };
    assert_eq!(path.as_bytes(), expected);
    assert_eq!(hit.value, *path);
    if original_exists {
        assert_eq!(
            fs::read(std::ffi::OsStr::from_bytes(hit.value.as_bytes()))?,
            b"original file\n"
        );
    }

    worker
        .send(Request::Preview {
            request_id: 3,
            session_id: 1,
            path: path.clone(),
            line: None,
            before: None,
            after: None,
        })
        .await?;
    timeout(Duration::from_secs(5), async {
        loop {
            if let Reply::Preview {
                request_id: 3,
                preview,
            } = worker.read_reply_as::<WireValue<'static>>().await?
            {
                if original_exists {
                    assert!(preview.error.is_none(), "{:?}", preview.error);
                    assert_eq!(preview.lines, ["original file"]);
                } else {
                    assert!(preview.error.is_some());
                    assert!(preview.lines.is_empty());
                }
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    worker
        .send(Request::Accept {
            request_id: 4,
            session_id: 1,
            values: vec![hit.value.clone()],
        })
        .await?;
    timeout(Duration::from_secs(5), async {
        loop {
            if let Reply::Ack { request_id: 4 } =
                worker.read_reply_as::<WireValue<'static>>().await?
            {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    worker.shutdown(5).await
}

#[cfg(unix)]
fn write_path_list_config(config: &Path) -> Result<()> {
    fs::write(
        config,
        "[history]\nenabled = false\n[update]\nmode = 'off'\n\
         [sources.listed]\nkind = 'path_list'\nfile = 'paths'\n",
    )?;
    Ok(())
}

#[tokio::test]
async fn argv_source_keeps_labels_separate_from_actions_in_cli_and_worker() -> Result<()> {
    let work = tempfile::tempdir()?;
    let root = work.path();
    let config = root.join("kiri.toml");
    let path = root.join("target.txt");
    fs::write(&path, "preview content\n")?;
    fs::write(
        root.join("candidate records.jsonl"),
        format!(
            "{}\n{}\n",
            serde_json::json!({"text": "needle label", "path": "target.txt"}),
            serde_json::json!({"text": path.to_str().context("UTF-8 fixture path")?}),
        ),
    )?;
    let init = Command::new("git")
        .args(["init", "--quiet", "--template="])
        .current_dir(root)
        .output()
        .await?;
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let blob = Command::new("git")
        .args(["hash-object", "-w", "--", "candidate records.jsonl"])
        .current_dir(root)
        .output()
        .await?;
    assert!(
        blob.status.success(),
        "{}",
        String::from_utf8_lossy(&blob.stderr)
    );
    let blob = std::str::from_utf8(&blob.stdout)?.trim();
    fs::write(
        &config,
        format!(
            r#"[history]
enabled = false
[sources.commands]
kind = 'command'
argv = ['git', 'cat-file', 'blob', '{blob}']
[pickers.commands.matcher]
mode = 'exact'
[pickers.commands]
display_format = '''{{% raw %}}{{% if path is defined %}}{{{{ text }}}} -> {{{{ path | path_file_name }}}}{{% else %}}plain: {{{{ text }}}}{{% endif %}}{{% endraw %}}'''
"#,
        ),
    )?;

    let output = kiri(&config)
        .args(["pick", "commands"])
        .arg(root)
        .args(["--filter", "needle", "--print0"])
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout.strip_suffix(b"\0"),
        Some(path.as_os_str().as_encoded_bytes())
    );
    let output = kiri(&config)
        .args(["pick", "commands", "--filter", "target.txt", "--print0"])
        .current_dir(root)
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout.strip_suffix(b"\0"),
        Some(path.as_os_str().as_encoded_bytes())
    );

    let mut worker = Worker::start(&config).await?;
    let Reply::Hello { capabilities } = worker.read_reply().await? else {
        bail!("worker did not answer hello");
    };
    assert!(
        capabilities
            .iter()
            .any(|value| value == NAMED_SOURCES_CAPABILITY)
    );
    let hit = worker
        .open_hit(named_source("commands", root), "needle")
        .await?;
    assert_eq!(hit.text, "needle label -> target.txt");
    assert_eq!(Path::new(&hit.value), path);
    assert_eq!(hit.path.as_deref().map(Path::new), Some(path.as_path()));

    worker
        .send(Request::Query {
            request_id: 3,
            session_id: 1,
            revision: 1,
            query: "target.txt".into(),
        })
        .await?;
    let plain = worker.settled_hit(1).await?;
    assert_eq!(plain.text, format!("plain: {}", path.display()));
    assert_eq!(plain.value, hit.value);
    assert_eq!(plain.path, None);
    worker.shutdown(4).await
}

#[tokio::test]
async fn pick_files_and_grep_match_legacy_commands() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    write_config(&config, &[])?;
    let root = work.path().join("root");
    fs::create_dir(&root)?;
    fs::write(root.join("needle.txt"), "the needle\n")?;
    for name in ["files", "grep"] {
        let legacy = kiri(&config)
            .arg(name)
            .arg(&root)
            .args(["--filter", "needle", "--matcher", "exact", "--print0"])
            .output()
            .await?;
        let named = kiri(&config)
            .args(["pick", name])
            .arg(&root)
            .args(["--filter", "needle", "--matcher", "exact", "--print0"])
            .output()
            .await?;
        assert!(legacy.status.success() && named.status.success());
        assert_eq!(named.stdout, legacy.stdout);
    }
    let mut worker = Worker::start(&config).await?;
    let grep = worker
        .open_hit(named_source("grep", &root), "needle")
        .await?;
    assert_eq!((grep.line, grep.column), (Some(1), Some(5)));
    assert_eq!(Path::new(&grep.value), root.join("needle.txt"));
    assert_eq!(grep.path, None);
    worker.shutdown(3).await
}

#[tokio::test]
async fn missing_names_and_builtin_collisions_report_errors() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
    write_config(&config, &[])?;
    let output = kiri(&config)
        .args(["pick", "absent", "--filter", ""])
        .output()
        .await?;
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains(r#"unknown source "absent""#));

    let mut worker = Worker::start(&config).await?;
    worker.open(named_source("absent", work.path()), "").await?;
    let error = timeout(Duration::from_secs(5), async {
        loop {
            if let Err(error) = worker.read_reply().await {
                return error;
            }
        }
    })
    .await?;
    assert!(error.to_string().contains(r#"unknown source "absent""#));
    worker.shutdown(3).await?;

    fs::write(
        &config,
        "[sources.files]\nkind = 'path_list'\nfile = 'anything'\n",
    )?;
    let output = kiri(&config)
        .args(["pick", "files", "--filter", ""])
        .output()
        .await?;
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains(r#"source name "files" is reserved"#));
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
async fn worker_git_files_use_relative_paths_by_default_and_allow_overrides() -> Result<()> {
    let work = tempfile::tempdir()?;
    let config = work.path().join("kiri.toml");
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

    let formats = [
        ("files", NAME_FORMAT),
        ("items", "item: {{ text }}"),
        ("git_files", "tracked: {{ path }}"),
    ];
    let subdirectory = root.join("src");
    for (source, formats, expected) in [
        (
            Source::GitFiles {
                root: subdirectory.to_string_lossy().into_owned(),
            },
            &formats[..2],
            "src/report.txt",
        ),
        (
            named_source("git_files", &subdirectory),
            &formats[..],
            "tracked: src/report.txt",
        ),
    ] {
        write_config(&config, formats)?;
        let mut worker = Worker::start(&config).await?;
        let hit = worker.open_hit(source, "report.txt").await?;
        assert_eq!(hit.path, None);
        assert_eq!(hit.text, expected);
        assert!(hit.styles.is_empty());
        assert!(Path::new(&hit.value).is_absolute());
        assert_eq!(
            fs::canonicalize(&hit.value)?,
            root.join("src/report.txt").canonicalize()?
        );
        worker.shutdown(3).await?;
    }
    Ok(())
}

fn named_source(name: &str, root: &Path) -> Source {
    Source::Named {
        name: name.into(),
        root: root.to_string_lossy().into_owned(),
    }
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
enum Reply<V = String> {
    #[cfg(unix)]
    Ack {
        request_id: u64,
    },
    Hello {
        #[serde(default)]
        capabilities: Vec<String>,
    },
    Snapshot {
        revision: u64,
        snapshot: Snapshot<V>,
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
struct Snapshot<V = String> {
    discovering: bool,
    matching: bool,
    results: Vec<Hit<V>>,
    error: Option<String>,
    warning: Option<String>,
}

#[derive(Deserialize)]
struct Hit<V = String> {
    id: u64,
    text: String,
    value: V,
    path: Option<V>,
    ranges: Vec<(usize, usize)>,
    #[serde(default)]
    styles: Vec<WireStyle>,
    line: Option<u32>,
    column: Option<u32>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct WireStyle {
    start: usize,
    end: usize,
    style: String,
}

impl WireStyle {
    fn new(start: usize, end: usize, style: &str) -> Self {
        Self {
            start,
            end,
            style: style.into(),
        }
    }
}

#[derive(Deserialize)]
struct PreviewReply {
    path: String,
    lines: Vec<String>,
    error: Option<String>,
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
        self.read_reply_as().await
    }

    async fn read_reply_as<V: serde::de::DeserializeOwned>(&mut self) -> Result<Reply<V>> {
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
        self.settled_snapshot_as(expected_revision).await
    }

    async fn settled_snapshot_as<V: serde::de::DeserializeOwned>(
        &mut self,
        expected_revision: u64,
    ) -> Result<Snapshot<V>> {
        timeout(Duration::from_secs(5), async {
            loop {
                if let Reply::Snapshot { revision, snapshot } = self.read_reply_as().await?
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
    let filename = "資料.txt";
    let dir_start = filename.len() + 2;
    assert_eq!(default_hit.text, "資料.txt  parent-only");
    assert_eq!(default_hit.ranges, [(dir_start, default_hit.text.len())]);
    assert_eq!(default_hit.styles.len(), 2);
    assert_eq!(Path::new(&default_hit.value), file.as_path());
    default_worker.shutdown(3).await?;

    write_config(
        &default_config,
        &[("files", "{% set parts = path %}{{ parts }}")],
    )?;
    let mut plain_worker = Worker::start(&default_config).await?;
    let plain_hit = plain_worker
        .open_hit(files_source(&root), "parent-only")
        .await?;
    assert_eq!(plain_hit.text, relative.to_string_lossy());
    assert!(plain_hit.styles.is_empty());
    assert_eq!(plain_hit.ranges, [(0, "parent-only".len())]);
    plain_worker.shutdown(3).await?;
    let output = kiri(&default_config)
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

    let mut worker = Worker::start(&config).await?;
    let hit = worker.open_hit(files_source(&root), "parent-only").await?;
    assert_eq!(hit.text, "資料.txt");
    assert_eq!(Path::new(&hit.value), file.as_path());
    assert!(hit.ranges.is_empty());
    assert!(hit.styles.is_empty());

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
            path: updated.value.into(),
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
                assert!(preview.error.is_none(), "{:?}", preview.error);
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    worker.shutdown(5).await
}
