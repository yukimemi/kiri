use kiri_core::{CandidateInput, MatcherMode, ProviderEvent, Session, SessionOptions, Snapshot};
use std::{sync::Arc, time::Instant};
use tokio::sync::watch;

async fn wait_for(
    rx: &mut watch::Receiver<Arc<Snapshot>>,
    predicate: impl Fn(&Snapshot) -> bool,
) -> Arc<Snapshot> {
    loop {
        let snapshot = rx.borrow_and_update().clone();
        if predicate(&snapshot) {
            return snapshot;
        }
        rx.changed().await.expect("session ended");
    }
}

#[tokio::main]
async fn main() {
    let count = std::env::args()
        .nth(1)
        .map(|value| value.parse::<usize>().expect("candidate count"))
        .unwrap_or(10_000);
    assert!(count > 0);
    let matcher = std::env::args()
        .nth(2)
        .map(|value| value.parse::<MatcherMode>().expect("matcher mode"))
        .unwrap_or(MatcherMode::Fuzzy);
    let started = Instant::now();
    let (session, input) = Session::start(SessionOptions {
        matcher,
        ..Default::default()
    });
    let mut rx = session.subscribe();
    tokio::spawn(async move {
        for i in 0..count {
            let text = format!("src/module_{:03}/file_{i:08}.rs", i % 100);
            if input
                .send(ProviderEvent::Candidate(CandidateInput::new(
                    &text,
                    text.as_bytes().to_vec(),
                )))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    wait_for(&mut rx, |s| !s.results.is_empty()).await;
    println!("first result: {:?}", started.elapsed());
    let settled = wait_for(&mut rx, |s| !s.discovering && !s.matching).await;
    println!(
        "discovery + sort: {:?} ({} candidates)",
        started.elapsed(),
        settled.candidates
    );
    for query in ["mod", "file_000", "rs"] {
        let started = Instant::now();
        let revision = session.set_query(query);
        wait_for(&mut rx, |s| {
            s.revision == revision && (!s.results.is_empty() || !s.matching)
        })
        .await;
        let first = started.elapsed();
        let settled = wait_for(&mut rx, |s| {
            s.revision == revision && !s.discovering && !s.matching
        })
        .await;
        println!(
            "query {query:?}: first {first:?}, settled {:?}, {} matches",
            started.elapsed(),
            settled.matched
        );
    }
}
