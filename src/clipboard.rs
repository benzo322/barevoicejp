//! クリップボード復元の遅延実行。
//!
//! 復元待ちで推論ワーカーを止めず、新しい貼り付けが始まったら世代番号で
//! 古い復元を無効化する。テキスト形式が無いクリップボードは復元対象に
//! しない（画像・ファイル等を空のテキストで置き換えない）。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::win;

enum RestoreMessage {
    Schedule(RestorePlan),
    Shutdown,
}

struct RestorePlan {
    due: Instant,
    generation: u64,
    text: String,
}

pub(crate) struct ClipboardRestore {
    generation: Arc<AtomicU64>,
    /// 世代番号の確認と復元書き込みを新しい書き込み開始と直列化する。
    serial: Arc<Mutex<()>>,
    tx: Sender<RestoreMessage>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl ClipboardRestore {
    pub(crate) fn start() -> Result<Arc<Self>, String> {
        let (tx, rx) = channel();
        let generation = Arc::new(AtomicU64::new(0));
        let serial = Arc::new(Mutex::new(()));
        let generation_thread = Arc::clone(&generation);
        let serial_thread = Arc::clone(&serial);
        let worker = thread::Builder::new()
            .name("BAREVoiceJP-clipboard-restore".to_string())
            .spawn(move || restore_loop(rx, generation_thread, serial_thread))
            .map_err(|exc| format!("クリップボード復元スレッドを開始できません: {exc}"))?;
        Ok(Arc::new(Self {
            generation,
            serial,
            tx,
            worker: Mutex::new(Some(worker)),
        }))
    }

    /// 新しいクリップボード書き込みを開始する。以前の復元予約は無効になる。
    pub(crate) fn begin_write(&self) -> u64 {
        let _serial = self
            .serial
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 退避対象にする現在のテキスト。テキスト形式が無い・空なら `None`。
    pub(crate) fn read_text_snapshot(&self) -> Result<Option<String>, String> {
        win::clipboard_get_text_snapshot()
    }

    /// 既に `begin_write` で払い出した世代の書き込みとしてテキストを置く。
    pub(crate) fn write_text(&self, text: &str) -> Result<(), String> {
        win::clipboard_set(text)
    }

    /// 指定世代がまだ最新なら、遅延後に元のテキストへ戻す。
    pub(crate) fn schedule_restore(&self, generation: u64, text: String, delay: Duration) {
        let plan = RestorePlan {
            due: Instant::now() + delay,
            generation,
            text,
        };
        let _ = self.tx.send(RestoreMessage::Schedule(plan));
    }

    pub(crate) fn shutdown(&self) {
        let _ = self.tx.send(RestoreMessage::Shutdown);
        if let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = worker.join();
        }
    }
}

fn restore_loop(rx: Receiver<RestoreMessage>, generation: Arc<AtomicU64>, serial: Arc<Mutex<()>>) {
    let mut pending: Option<RestorePlan> = None;
    loop {
        let restored = {
            let _serial = serial
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let current = generation.load(Ordering::SeqCst);
            if let Some(text) = take_due_restore(&mut pending, Instant::now(), current) {
                if let Err(exc) = win::clipboard_set(&text) {
                    crate::warn!("クリップボードを復元できません: {exc}");
                }
                true
            } else {
                false
            }
        };
        if restored {
            continue;
        }

        let wait = pending
            .as_ref()
            .map(|plan| plan.due.saturating_duration_since(Instant::now()));
        let message = match wait {
            Some(duration) => match rx.recv_timeout(duration) {
                Ok(message) => message,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(message) => message,
                Err(_) => break,
            },
        };
        match message {
            RestoreMessage::Schedule(plan) => pending = Some(plan),
            RestoreMessage::Shutdown => break,
        }
    }
}

/// 期限が来た予約を取り出し、現在の世代と一致する場合だけ復元テキストを返す。
///
/// 期限切れの予約は古い世代でもここで破棄し、pending を解放する。
fn take_due_restore(
    pending: &mut Option<RestorePlan>,
    now: Instant,
    current_generation: u64,
) -> Option<String> {
    let plan = pending.as_ref()?;
    if now < plan.due {
        return None;
    }
    let plan = pending.take()?;
    (plan.generation == current_generation).then_some(plan.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(due: Instant, generation: u64, text: &str) -> RestorePlan {
        RestorePlan {
            due,
            generation,
            text: text.to_string(),
        }
    }

    #[test]
    fn waits_until_due_before_restoring() {
        let now = Instant::now();
        let mut pending = Some(plan(now + Duration::from_millis(50), 1, "old"));
        assert_eq!(take_due_restore(&mut pending, now, 1), None);
        assert!(pending.is_some());
        assert_eq!(
            take_due_restore(&mut pending, now + Duration::from_millis(50), 1),
            Some("old".to_string())
        );
        assert!(pending.is_none());
    }

    #[test]
    fn newer_generation_cancels_stale_restore() {
        let now = Instant::now();
        let mut pending = Some(plan(now, 1, "old"));
        assert_eq!(take_due_restore(&mut pending, now, 2), None);
        assert!(pending.is_none(), "古い予約は消費されるべき");
    }

    #[test]
    fn later_schedule_restores_only_the_current_generation() {
        let now = Instant::now();
        let mut pending = Some(plan(now + Duration::from_millis(10), 2, "new"));
        assert_eq!(
            take_due_restore(&mut pending, now + Duration::from_millis(10), 2),
            Some("new".to_string())
        );
    }
}
