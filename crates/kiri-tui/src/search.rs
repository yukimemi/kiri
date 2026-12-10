use std::sync::Arc;

use anyhow::Result;
use kiri_core::{GrepSession, HistoryMap, Session, Snapshot};
use tokio::sync::{oneshot, watch};

pub type HistoryReceiver = oneshot::Receiver<Result<Arc<HistoryMap>>>;

/// A query-driven stream of snapshots for the terminal picker.
pub trait Search {
    fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>>;
    fn set_query(&self, query: String) -> u64;
    /// Sources without history ignore it.
    fn set_history(&self, _stats: Arc<HistoryMap>) -> u64 {
        0
    }
}

impl Search for Session {
    fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        Session::subscribe(self)
    }

    fn set_query(&self, query: String) -> u64 {
        Session::set_query(self, query)
    }

    fn set_history(&self, stats: Arc<HistoryMap>) -> u64 {
        Session::set_history(self, stats)
    }
}

impl Search for GrepSession {
    fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        GrepSession::subscribe(self)
    }

    fn set_query(&self, query: String) -> u64 {
        GrepSession::set_query(self, query)
    }
}
