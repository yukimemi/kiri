#![cfg(unix)]

use anyhow::{Result, ensure};
use kiri_protocol::{Request, SearchOptions, Source, VERSION, read_frame, write_frame};
use serde::Deserialize;
use std::{process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Reply {
    Ack {
        request_id: u64,
    },
    Preview {
        request_id: u64,
        preview: Preview,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Preview {
    error: Option<String>,
}

#[tokio::test]
async fn items_fifo_preview_does_not_block_worker_shutdown() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("preview.fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()?
            .success()
    );
    let config = dir.path().join("kiri.toml");
    std::fs::write(
        &config,
        "[history]\nenabled = false\n[update]\nmode = \"off\"\n",
    )?;
    let mut worker = Command::new(env!("CARGO_BIN_EXE_kiri"))
        .arg("--config")
        .arg(config)
        .args(["serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = worker.stdin.take().unwrap();
    let mut output = worker.stdout.take().unwrap();

    let result = timeout(Duration::from_secs(5), async {
        write_frame(
            &mut input,
            &Request::Hello {
                request_id: 1,
                version: VERSION,
            },
        )
        .await?;
        let mut exchange = async |request| -> Result<Reply> {
            write_frame(&mut input, &request).await?;
            while let Some(reply) = read_frame::<_, Reply>(&mut output).await? {
                if !matches!(reply, Reply::Other) {
                    return Ok(reply);
                }
            }
            anyhow::bail!("worker closed stdout before replying")
        };
        let opened = exchange(Request::Open {
            request_id: 2,
            session_id: 1,
            revision: 1,
            query: String::new(),
            source: Source::Items { items: Vec::new() },
            options: SearchOptions::default(),
        })
        .await?;
        assert!(matches!(opened, Reply::Ack { request_id: 2 }));
        let previewed = exchange(Request::Preview {
            request_id: 3,
            session_id: 1,
            path: path.to_str().unwrap().into(),
            line: None,
            before: None,
            after: None,
        })
        .await?;
        assert!(matches!(previewed, Reply::Preview { request_id: 3, preview } if preview.error.is_some()));
        let closed = exchange(Request::Close {
            request_id: 4,
            session_id: 1,
        })
        .await?;
        assert!(matches!(closed, Reply::Ack { request_id: 4 }));
        let stopped = exchange(Request::Shutdown { request_id: 5 }).await?;
        assert!(matches!(stopped, Reply::Ack { request_id: 5 }));
        ensure!(
            worker.wait().await?.success(),
            "worker did not exit successfully"
        );
        Ok(())
    })
    .await;
    if result.is_err() {
        worker.kill().await?;
    }
    result?
}
