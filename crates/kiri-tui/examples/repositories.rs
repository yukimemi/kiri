use kiri_tui::{
    Options,
    kiri_core::{CandidateInput, SessionOptions},
    select,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let items = [
        CandidateInput::new("my-project", b"/repos/my-project".to_vec()),
        CandidateInput::new("other-project", b"/repos/other-project".to_vec()),
    ];
    let outcome = select(
        items,
        SessionOptions::default(),
        Options {
            prompt: Some("Repository".into()),
            ..Default::default()
        },
    )
    .await?;
    if let Some(selected) = outcome.accepted {
        for item in selected {
            println!("{}", String::from_utf8_lossy(&item.value));
        }
    }
    Ok(())
}
