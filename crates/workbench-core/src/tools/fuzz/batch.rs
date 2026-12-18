//! Background comparison of saved responses with bounded result delivery.
//! The caller drains results in input order. Dropping the receiver stops the
//! job, including while paused. Control changes apply between records.

use std::{sync::Arc, time::Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

use super::{Analyzer, ResultRow};
use crate::net::OutboundResponse;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum AnalysisState {
    Running,
    Paused,
    Cancelled,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnalysisProgress {
    pub state: AnalysisState,
    pub total: usize,
    /// Number of results delivered to the channel, including errors.
    pub processed: usize,
    pub errors: usize,
    /// Average records per second since start, sampled after each record.
    pub records_per_second: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AnalysisFailure {
    pub exchange_id: Option<i64>,
    pub message: String,
}

#[derive(Clone)]
pub struct AnalysisControl(watch::Sender<AnalysisProgress>);

impl AnalysisControl {
    fn transition(&self, next: AnalysisState) {
        self.0.send_if_modified(|progress| {
            if matches!(
                progress.state,
                AnalysisState::Cancelled | AnalysisState::Finished
            ) || progress.state == next
            {
                return false;
            }
            progress.state = next;
            true
        });
    }

    pub fn pause(&self) {
        self.transition(AnalysisState::Paused);
    }

    pub fn resume(&self) {
        self.transition(AnalysisState::Running);
    }

    pub fn cancel(&self) {
        self.transition(AnalysisState::Cancelled);
    }

    pub fn progress(&self) -> AnalysisProgress {
        *self.0.borrow()
    }

    pub fn subscribe(&self) -> watch::Receiver<AnalysisProgress> {
        self.0.subscribe()
    }
}

pub struct AnalysisBatch {
    pub control: AnalysisControl,
    pub results: mpsc::Receiver<Result<ResultRow, AnalysisFailure>>,
}

impl Analyzer {
    /// Starts local analysis on the current Tokio runtime. The iterator must
    /// be nonblocking. Each response is parsed off the async executor. At most
    /// one delivered row waits in the channel before input consumption stops.
    pub fn batch(
        self,
        mut responses: impl ExactSizeIterator<Item = OutboundResponse> + Send + 'static,
        literal: Option<String>,
        baseline: Option<ResultRow>,
    ) -> AnalysisBatch {
        let total = responses.len();
        let (progress, mut changes) = watch::channel(AnalysisProgress {
            state: if total == 0 {
                AnalysisState::Finished
            } else {
                AnalysisState::Running
            },
            processed: 0,
            total,
            errors: 0,
            records_per_second: 0.0,
        });
        let (tx, results) = mpsc::channel(1);
        let control = AnalysisControl(progress.clone());
        let worker = control.clone();
        let analysis = Arc::new((self, literal, baseline));
        tokio::spawn(async move {
            let start = Instant::now();
            loop {
                let state = changes.borrow_and_update().state;
                match state {
                    AnalysisState::Finished | AnalysisState::Cancelled => break,
                    AnalysisState::Paused => {
                        tokio::select! {
                            _ = changes.changed() => continue,
                            _ = tx.closed() => { worker.cancel(); break; }
                        }
                    }
                    AnalysisState::Running => {}
                }
                let permit = tokio::select! {
                    biased;
                    _ = changes.changed() => continue,
                    result = tx.reserve() => match result {
                        Ok(permit) => permit,
                        Err(_) => { worker.cancel(); break; }
                    }
                };
                let Some(response) = responses.next() else {
                    worker.transition(AnalysisState::Finished);
                    break;
                };
                let exchange_id = response.exchange_id;
                let shared = analysis.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let (analyzer, literal, baseline) = &*shared;
                    analyzer.analyze(&response, literal.as_deref(), baseline.as_ref())
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|row| row.map_err(|e| e.to_string()))
                .map_err(|message| AnalysisFailure {
                    exchange_id,
                    message,
                });
                progress.send_if_modified(|p| {
                    if p.state == AnalysisState::Cancelled {
                        return false;
                    }
                    p.processed += 1;
                    p.errors += usize::from(result.is_err());
                    let elapsed = start.elapsed().as_secs_f64().max(f64::EPSILON);
                    p.records_per_second = p.processed as f64 / elapsed;
                    if p.processed == p.total {
                        p.state = AnalysisState::Finished;
                    }
                    permit.send(result);
                    true
                });
            }
        });
        AnalysisBatch { control, results }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fuzz::AnalysisConfig;

    fn start(total: usize) -> AnalysisBatch {
        let responses = (0..total).map(|i| OutboundResponse {
            raw: if i == 1 {
                vec![]
            } else {
                b"HTTP/1.1 200 OK\n\nhello".to_vec()
            },
            elapsed: Default::default(),
            exchange_id: Some(i as i64),
        });
        AnalysisConfig::default()
            .compile()
            .unwrap()
            .batch(responses, Some("hello".into()), None)
    }

    #[tokio::test]
    async fn pause_resume_and_recover_after_a_parse_error() {
        let AnalysisBatch {
            control,
            mut results,
        } = start(3);
        control.pause();
        tokio::task::yield_now().await;
        assert_eq!(control.progress().state, AnalysisState::Paused);
        assert!(results.try_recv().is_err());
        control.resume();
        assert!(results.recv().await.unwrap().unwrap().reflected);
        assert_eq!(
            results.recv().await.unwrap().unwrap_err().exchange_id,
            Some(1)
        );
        assert_eq!(results.recv().await.unwrap().unwrap().exchange_id, Some(2));
        assert!(results.recv().await.is_none());
        control.cancel();
        let p = control.progress();
        assert_eq!(
            (p.state, p.processed, p.errors, p.total),
            (AnalysisState::Finished, 3, 1, 3)
        );
        assert!(p.records_per_second.is_finite());
    }

    #[tokio::test]
    async fn cancellation_unblocks_full_channel_and_is_terminal() {
        let AnalysisBatch {
            control,
            mut results,
        } = start(100);
        let mut updates = control.subscribe();
        updates.wait_for(|p| p.processed == 1).await.unwrap();
        control.cancel();
        control.resume();
        assert!(results.recv().await.unwrap().is_ok());
        assert!(results.recv().await.is_none());
        assert_eq!(control.progress().state, AnalysisState::Cancelled);
        assert_eq!(control.progress().processed, 1);
    }

    #[tokio::test]
    async fn dropping_receiver_stops_paused_analysis() {
        let AnalysisBatch { control, results } = start(3);
        let mut updates = control.subscribe();
        control.pause();
        drop(results);
        updates
            .wait_for(|p| p.state == AnalysisState::Cancelled)
            .await
            .unwrap();
        assert_eq!(control.progress().processed, 0);
    }

    #[tokio::test]
    async fn empty_batch_is_immediately_complete() {
        let mut batch = start(0);
        assert_eq!(batch.control.progress().state, AnalysisState::Finished);
        assert!(batch.results.recv().await.is_none());
    }
}
