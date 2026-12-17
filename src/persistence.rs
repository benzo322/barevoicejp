//! 履歴・統計の単一 writer スレッド。
//!
//! 貼り付け処理からディスク flush を切り離し、状態変更時の世代番号で
//! 古いスナップショットが新しい状態（特に履歴削除後）を上書きしないようにする。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};

use crate::history::{self, History};
use crate::stats::{self, Stats};

pub(crate) enum PersistJob {
    History { seq: u64, snapshot: History },
    Stats { seq: u64, snapshot: Stats },
    Shutdown,
}

/// 最後に投入された世代番号。writer はこれより古い job を捨てる。
pub(crate) struct PersistGate {
    latest_history: AtomicU64,
    latest_stats: AtomicU64,
}

impl PersistGate {
    fn new() -> Self {
        Self {
            latest_history: AtomicU64::new(0),
            latest_stats: AtomicU64::new(0),
        }
    }

    fn note_history(&self, seq: u64) {
        self.latest_history.fetch_max(seq, Ordering::SeqCst);
    }

    fn note_stats(&self, seq: u64) {
        self.latest_stats.fetch_max(seq, Ordering::SeqCst);
    }

    fn accepts_history(&self, seq: u64) -> bool {
        seq >= self.latest_history.load(Ordering::SeqCst)
    }

    fn accepts_stats(&self, seq: u64) -> bool {
        seq >= self.latest_stats.load(Ordering::SeqCst)
    }
}

/// 非同期保存キュー。
pub(crate) struct PersistQueue {
    tx: Sender<PersistJob>,
    gate: Arc<PersistGate>,
    next_history: AtomicU64,
    next_stats: AtomicU64,
}

impl PersistQueue {
    /// writer スレッドを起動し、保存キューと join ハンドルを返す。
    pub(crate) fn start() -> Result<(Arc<Self>, JoinHandle<()>), String> {
        let (tx, rx) = channel();
        let gate = Arc::new(PersistGate::new());
        let queue = Arc::new(Self {
            tx,
            gate: Arc::clone(&gate),
            next_history: AtomicU64::new(0),
            next_stats: AtomicU64::new(0),
        });
        let worker = thread::Builder::new()
            .name("BAREVoiceJP-persist".to_string())
            .spawn(move || writer_loop(rx, gate))
            .map_err(|exc| format!("永続化ワーカーを開始できません: {exc}"))?;
        Ok((queue, worker))
    }

    /// 状態を変更した順番で履歴の世代番号を払い出す。
    pub(crate) fn next_history_seq(&self) -> u64 {
        self.next_history.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 状態を変更した順番で統計の世代番号を払い出す。
    pub(crate) fn next_stats_seq(&self) -> u64 {
        self.next_stats.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 履歴スナップショットを保存キューへ積む。
    pub(crate) fn enqueue_history(&self, seq: u64, snapshot: History) {
        self.gate.note_history(seq);
        if self.tx.send(PersistJob::History { seq, snapshot }).is_err() {
            crate::warn!("履歴 writer が停止しているため保存できません");
        }
    }

    /// 統計スナップショットを保存キューへ積む。
    pub(crate) fn enqueue_stats(&self, seq: u64, snapshot: Stats) {
        self.gate.note_stats(seq);
        if self.tx.send(PersistJob::Stats { seq, snapshot }).is_err() {
            crate::warn!("統計 writer が停止しているため保存できません");
        }
    }

    /// writer に残りの job を処理して終了するよう指示する。
    pub(crate) fn shutdown(&self) {
        let _ = self.tx.send(PersistJob::Shutdown);
    }
}

fn writer_loop(rx: Receiver<PersistJob>, gate: Arc<PersistGate>) {
    while let Ok(job) = rx.recv() {
        let shutdown = process_job(job, &gate);
        if shutdown {
            // 別 sender からの保存依頼が Shutdown より後ろに並ぶ場合があるため、
            // 終了前に溜まっている job をすべて処理する。
            while let Ok(job) = rx.try_recv() {
                let _ = process_job(job, &gate);
            }
            break;
        }
    }
}

/// 1 job を処理し、Shutdown なら true を返す。
fn process_job(job: PersistJob, gate: &PersistGate) -> bool {
    match job {
        PersistJob::History { seq, snapshot } => {
            if gate.accepts_history(seq)
                && let Err(exc) = snapshot.save(std::path::Path::new(history::HISTORY_PATH))
            {
                crate::warn!("認識履歴を保存できません: {exc}");
            }
        }
        PersistJob::Stats { seq, snapshot } => {
            if gate.accepts_stats(seq)
                && let Err(exc) = snapshot.save(std::path::Path::new(stats::STATS_PATH))
            {
                crate::warn!("累積実績を保存できません: {exc}");
            }
        }
        PersistJob::Shutdown => return true,
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_generation_is_rejected_after_history_clear() {
        let gate = PersistGate::new();
        // record(seq=1) → clear(seq=2) の順に状態が進んだ後、
        // 遅れて届いた seq=1 の保存は適用しない。
        gate.note_history(2);
        assert!(!gate.accepts_history(1));
        assert!(gate.accepts_history(2));
    }

    #[test]
    fn history_and_stats_generations_are_independent() {
        let gate = PersistGate::new();
        gate.note_stats(3);
        assert!(!gate.accepts_stats(1));
        assert!(gate.accepts_stats(3));
        gate.note_history(5);
        assert!(!gate.accepts_history(1));
        assert!(gate.accepts_history(5));
        assert!(gate.accepts_stats(3), "履歴の更新で統計の世代が変わった");
    }
}
