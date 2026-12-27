//! Push-to-Talk のオーケストレーション。
//!
//! フックコールバック (メインスレッド) は状態遷移と録音範囲の決定だけを行い、
//! 推論と貼り付けは 1 本のワーカースレッドで直列化する。

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use crate::audio::{AudioCapture, RingBuffer};
use crate::auto_dict;
use crate::auto_store;
use crate::clipboard::ClipboardRestore;
use crate::config::{self, Config};
use crate::engine::Engine;
use crate::history::{self, History, HistoryEntry};
use crate::ime;
use crate::models;
use crate::persistence::PersistQueue;
use crate::preview::{LocalAgreement, PreviewSnapshot};
use crate::state::{
    AppState, HybridRelease, HybridState, PressOutcome, ReleaseOutcome, StateMachine, VisualState,
};
use crate::stats::{self, Stats};
use crate::telemetry::{Telemetry, UtteranceEvent};
use crate::text::{self, TextFormatter, WordEntry};
use crate::uia_watch;
use crate::vad::Vad;
use crate::win;
use crate::{debug, error, info, sound, warn};

/// Mutex のポイズニングを無視して中身を取得する (録音は止めない)。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 確定した 1 発話のサンプル範囲。
struct Utterance {
    start_sample: u64,
    end_sample: u64,
    released_at: Instant,
    /// 録音終了時に前面だったウィンドウ。推論中に切り替わったら貼り付けない。
    target: usize,
}

/// 短い押下のあと、2回目の押下を待っている状態。
#[derive(Clone, Copy)]
struct PendingTap {
    deadline: Instant,
    released_at: Instant,
    position: u64,
}

/// ワーカースレッドへの指示。
enum Job {
    /// 推論と貼り付けを行う。
    Utterance(Utterance),
    /// ライブプレビューを開始する。`start_sample` は録音開始位置。
    PreviewStart { start_sample: u64 },
    /// ライブプレビューを破棄する (Esc・短すぎる押下など)。
    PreviewStop,
    /// 設定変更を反映してエンジンを再初期化する。
    Reconfigure,
    /// 辞書ファイルの更新を確認する。
    ///
    /// フックコールバックからファイル I/O を追い出すための非同期通知。
    CheckDictionaries,
    /// ワーカーを終了する。
    Shutdown,
}

/// ホットリロードで差し替える辞書。
#[derive(Default)]
struct Dicts {
    words: Vec<WordEntry>,
    external: Vec<(String, String)>,
}

/// ホットリロード判定用の更新時刻キャッシュ。
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct FileMtimes {
    replacements: Option<SystemTime>,
    hotwords: Option<SystemTime>,
    words: Option<SystemTime>,
}

impl FileMtimes {
    fn read() -> Self {
        Self {
            replacements: text::file_mtime_ns(Path::new(text::REPLACEMENTS_PATH)),
            hotwords: text::file_mtime_ns(Path::new(text::HOTWORDS_PATH)),
            words: text::file_mtime_ns(Path::new(text::WORDS_PATH)),
        }
    }
}

/// 設定画面の「読み」自動補完の結果。
#[derive(Clone, Debug, Default)]
pub(crate) struct ReadingPreview {
    pub(crate) target: String,
    pub(crate) reading: String,
    pub(crate) id: u64,
}

/// フックコールバックとワーカーが共有する状態。
///
/// `Mutex` はどれも短時間だけ保持し、推論中にキー入力を止めない。
pub(crate) struct Shared {
    config: Mutex<Config>,
    state: Mutex<StateMachine>,
    formatter: Mutex<TextFormatter>,
    dicts: Mutex<Dicts>,
    /// 自動辞書 (手動辞書とは別ファイル、手動辞書より低優先)。
    auto_dict: Mutex<auto_dict::AutoDictionary>,
    /// 貼り付け後の UIA 監視スレッドへの通知。
    auto_dict_tx: Sender<uia_watch::WatchCommand>,
    mtimes: Mutex<FileMtimes>,
    ring: Arc<Mutex<RingBuffer>>,
    xruns: Arc<AtomicU64>,
    tx: Sender<Job>,
    hotwords_supported: AtomicBool,
    engine_ready: AtomicBool,
    engine_building: AtomicBool,
    /// 終了処理へ入った。ワーカーは未処理ジョブを実行せず終了する。
    shutting_down: AtomicBool,
    engine_error: Mutex<Option<String>>,
    /// 設定画面の読み自動補完の直近結果。
    reading_preview: Mutex<Option<ReadingPreview>>,
    visual: Arc<AtomicU8>,
    /// 入力処理 (押下・離下・2回押し待ち) を直列化する。
    ///
    /// フックは専用スレッドで動くため、UI ティックの `poll_hybrid` と
    /// 入力イベントが同時に状態機械を触らないようにする。
    input: Mutex<()>,
    hybrid: Mutex<HybridState>,
    pending_tap: Mutex<Option<PendingTap>>,
    /// 累積文字数・発話回数。本文は保持しない。
    stats: Mutex<Stats>,
    /// 直近の認識テキスト (新しい順)。
    history: Mutex<History>,
    /// 履歴・統計の単一 writer スレッド。
    persistence: Arc<PersistQueue>,
    /// クリップボード復元の遅延実行。
    clipboard: Arc<ClipboardRestore>,
    /// 発話ごとの計測ログ (無効時は no-op)。
    telemetry: Arc<Telemetry>,
    /// 発話中のプレビュー (確定・仮)。オーバーレイが読む。
    preview: Arc<Mutex<PreviewSnapshot>>,
    /// プレビュー内容の世代番号。オーバーレイは変化時だけ読む。
    preview_generation: Arc<AtomicU64>,
    /// 履歴・辞書など UI キャッシュの元になる内容の世代番号。
    content_revision: AtomicU64,
    /// セルフアップデートの確認・ダウンロード状態。
    update: Mutex<crate::update::UpdateState>,
    /// 更新確認/適用スレッドの二重起動防止。
    update_busy: AtomicBool,
}

impl Shared {
    /// 辞書を読み込み、共有状態を初期化する。
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: Config,
        ring: Arc<Mutex<RingBuffer>>,
        xruns: Arc<AtomicU64>,
        tx: Sender<Job>,
        hotwords_supported: bool,
        engine_ready: bool,
        engine_error: Option<String>,
        persistence: Arc<PersistQueue>,
        clipboard: Arc<ClipboardRestore>,
        telemetry: Arc<Telemetry>,
        auto_dict_tx: Sender<uia_watch::WatchCommand>,
    ) -> Arc<Self> {
        text::ensure_hotwords_file(Path::new(text::HOTWORDS_PATH));
        text::ensure_words_file(Path::new(text::WORDS_PATH));
        let external = text::load_external_replacements(Path::new(text::REPLACEMENTS_PATH));
        let words = text::load_words(Path::new(text::WORDS_PATH));
        let auto_dict = auto_store::load(Path::new(auto_store::AUTO_CORRECTIONS_PATH));
        let formatter = build_formatter(&config, &auto_dict.replacements(), &external, &words);
        let hotwords_count = text::count_hotwords(Path::new(text::HOTWORDS_PATH));

        if config.denoise {
            warn!(
                "ノイズリダクションを無効化して続行します: \
                 このビルドは RNNoise 非対応です"
            );
        }
        info!(
            "ハイパス: {} / ノイズリダクション: OFF",
            if config.highpass { "ON" } else { "OFF" }
        );
        info!("置換辞書: {}件読み込み", external.len());
        info!("単語辞書: {}件読み込み", words.len());

        let hotword_status = if hotwords_count == 0 {
            "OFF (0単語)".to_string()
        } else if hotwords_supported {
            format!("ON ({hotwords_count}単語)")
        } else {
            format!("OFF ({hotwords_count}単語, このエンジンは未対応)")
        };
        info!("ホットワード: {hotword_status} / ホットリロード: 有効");

        Arc::new(Self {
            config: Mutex::new(config),
            state: Mutex::new(StateMachine::new()),
            formatter: Mutex::new(formatter),
            dicts: Mutex::new(Dicts { words, external }),
            auto_dict: Mutex::new(auto_dict),
            auto_dict_tx,
            mtimes: Mutex::new(FileMtimes::read()),
            ring,
            xruns,
            tx,
            hotwords_supported: AtomicBool::new(hotwords_supported),
            engine_ready: AtomicBool::new(engine_ready),
            engine_building: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            engine_error: Mutex::new(engine_error),
            reading_preview: Mutex::new(None),
            visual: Arc::new(AtomicU8::new(VisualState::Idle as u8)),
            input: Mutex::new(()),
            hybrid: Mutex::new(HybridState::default()),
            pending_tap: Mutex::new(None),
            stats: Mutex::new(Stats::load(Path::new(stats::STATS_PATH))),
            history: Mutex::new(History::load(Path::new(history::HISTORY_PATH))),
            persistence,
            clipboard,
            telemetry,
            preview: Arc::new(Mutex::new(PreviewSnapshot::default())),
            preview_generation: Arc::new(AtomicU64::new(0)),
            content_revision: AtomicU64::new(0),
            update: Mutex::new(crate::update::UpdateState::default()),
            update_busy: AtomicBool::new(false),
        })
    }

    /// 終了処理中か。ワーカー・貼り付け経路の中断判定に使う。
    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// 現在の設定のスナップショットを返す (UI・押下処理用)。
    pub(crate) fn snapshot(&self) -> Config {
        lock(&self.config).clone()
    }

    /// オーバーレイの表示状態を更新する。
    fn set_visual(&self, state: VisualState) {
        self.visual.store(state as u8, Ordering::SeqCst);
    }

    /// 設定画面からの変更を反映する。推論設定が変わった場合だけ
    /// ワーカーへエンジン再初期化を指示する。
    fn update_config(&self, config: Config) {
        let rebuild_engine = {
            let current = lock(&self.config);
            current.model != config.model
                || current.language != config.language
                || current.num_threads != config.num_threads
                || current.provider != config.provider
                || current.hotwords_score != config.hotwords_score
                || current.model_dir_override != config.model_dir_override
        };
        *lock(&self.config) = config;
        self.rebuild_formatter();
        if rebuild_engine {
            self.engine_ready.store(false, Ordering::SeqCst);
            let _ = self.tx.send(Job::Reconfigure);
        }
    }

    /// 設定画面へ渡す自動辞書の登録済みエントリ。
    pub(crate) fn auto_corrections(&self) -> Vec<auto_dict::AutoPair> {
        lock(&self.auto_dict).entries()
    }

    /// 設定画面へ渡す自動辞書の保留エントリ (あと 1 回で登録)。
    pub(crate) fn auto_pending(&self) -> Vec<auto_dict::AutoPair> {
        lock(&self.auto_dict).pending_pairs()
    }

    /// 手動辞書・単語辞書のキー。自動辞書の学習可否に使う。
    fn manual_dictionary_keys(&self) -> HashSet<String> {
        let config = lock(&self.config);
        let dicts = lock(&self.dicts);
        let mut replacements = config.replacements.clone();
        replacements.extend(dicts.external.iter().cloned());
        auto_dict::manual_keys(&replacements, &dicts.words)
    }

    /// 貼り付け後の修正ペアを 1 件学習する。2 回検知で自動登録へ昇格する。
    pub(crate) fn observe_auto_correction(
        &self,
        from: &str,
        to: &str,
    ) -> auto_dict::ObserveOutcome {
        let manual = self.manual_dictionary_keys();
        let outcome = {
            let mut store = lock(&self.auto_dict);
            let outcome = store.observe(from, to, &manual);
            if outcome.changed()
                && let Err(exc) =
                    auto_store::save(Path::new(auto_store::AUTO_CORRECTIONS_PATH), &store)
            {
                warn!("{exc}");
            }
            outcome
        };
        if outcome.changed() {
            self.rebuild_formatter();
            self.note_content_change();
        }
        outcome
    }

    /// 自動登録エントリを削除し、同じペアを再学習しないようブロックする。
    pub(crate) fn remove_auto_correction(&self, from: &str, to: &str) -> Result<(), String> {
        let (removed, save_result) = {
            let mut store = lock(&self.auto_dict);
            if !store.remove(from, to) {
                (false, Ok(()))
            } else {
                (
                    true,
                    auto_store::save(Path::new(auto_store::AUTO_CORRECTIONS_PATH), &store),
                )
            }
        };
        if !removed {
            return Err("自動辞書の項目が見つかりません".to_string());
        }
        // 保存に失敗してもメモリ上の整形器は削除後の状態へ揃える。
        self.rebuild_formatter();
        self.note_content_change();
        save_result
    }

    /// 貼り付け成功を自動辞書の監視スレッドへ通知する (非ブロッキング)。
    pub(crate) fn notify_pasted_for_auto_dict(&self, target: usize, text: &str) {
        if !self.snapshot().auto_dictionary {
            return;
        }
        let _ = self.auto_dict_tx.send(uia_watch::WatchCommand::Pasted {
            target,
            pasted: text.to_string(),
        });
    }

    /// 自動辞書の監視スレッドを止める。
    pub(crate) fn stop_auto_dict_watch(&self) {
        let _ = self.auto_dict_tx.send(uia_watch::WatchCommand::Shutdown);
    }

    /// 辞書ファイルを即座に再読み込みする (設定画面の編集・トレイメニュー)。
    fn reload_dictionaries(&self) {
        let external = text::load_external_replacements(Path::new(text::REPLACEMENTS_PATH));
        let words = text::load_words(Path::new(text::WORDS_PATH));
        {
            let mut dicts = lock(&self.dicts);
            dicts.external = external;
            dicts.words = words;
        }
        *lock(&self.mtimes) = FileMtimes::read();
        self.rebuild_formatter();
        self.note_content_change();
        info!("辞書を再読み込みしました");
    }

    /// エンジン初期化の結果を共有状態へ反映する。
    fn set_engine_result(&self, result: Result<Engine, String>) -> Option<Engine> {
        self.engine_building.store(false, Ordering::SeqCst);
        match result {
            Ok(engine) => {
                self.hotwords_supported
                    .store(engine.supports_hotwords(), Ordering::SeqCst);
                self.engine_ready.store(true, Ordering::SeqCst);
                *lock(&self.engine_error) = None;
                info!("推論エンジンを初期化しました");
                Some(engine)
            }
            Err(exc) => {
                self.engine_ready.store(false, Ordering::SeqCst);
                warn!("推論エンジンを初期化できません: {exc}");
                *lock(&self.engine_error) = Some(exc);
                None
            }
        }
    }

    /// エンジンの (準備完了, 初期化中, エラー) を返す。
    pub(crate) fn engine_status(&self) -> (bool, bool, Option<String>) {
        (
            self.engine_ready.load(Ordering::SeqCst),
            self.engine_building.load(Ordering::SeqCst),
            lock(&self.engine_error).clone(),
        )
    }

    /// 設定画面の「読み」欄へ返す読みを推論する。
    pub(crate) fn infer_reading(&self, target: &str) -> String {
        let dicts = lock(&self.dicts);
        text::infer_reading(target, &dicts.words)
    }

    /// 設定画面の読み自動補完の結果を保存する。
    pub(crate) fn set_reading_preview(&self, target: &str, reading: &str, id: u64) {
        *lock(&self.reading_preview) = if target.trim().is_empty() {
            None
        } else {
            Some(ReadingPreview {
                target: target.trim().to_string(),
                reading: reading.to_string(),
                id,
            })
        };
    }

    /// 設定画面の読み自動補完の直近結果。
    pub(crate) fn reading_preview(&self) -> Option<ReadingPreview> {
        lock(&self.reading_preview).clone()
    }

    /// オーバーレイが参照する表示状態。
    pub(crate) fn visual_state(&self) -> &Arc<AtomicU8> {
        &self.visual
    }

    /// 発話中のプレビュー (確定・仮)。オーバーレイが変化時にだけ読む。
    pub(crate) fn preview_snapshot(&self) -> PreviewSnapshot {
        lock(&self.preview).clone()
    }

    /// オーバーレイへ渡すプレビュー共有ハンドル。
    pub(crate) fn preview_state(&self) -> Arc<Mutex<PreviewSnapshot>> {
        Arc::clone(&self.preview)
    }

    /// プレビュー更新時に増える世代番号。
    pub(crate) fn preview_generation(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.preview_generation)
    }

    /// プレビューを更新する (ワーカーのみ)。
    fn set_preview(&self, snapshot: PreviewSnapshot) {
        *lock(&self.preview) = snapshot;
        self.preview_generation.fetch_add(1, Ordering::SeqCst);
    }

    /// プレビューを空にする (録音終了・破棄時)。
    fn clear_preview(&self) {
        self.set_preview(PreviewSnapshot::default());
    }

    /// 設定画面へ渡す単語辞書 (正式表記, 読み)。
    pub(crate) fn word_entries(&self) -> Vec<(String, Option<String>)> {
        lock(&self.dicts)
            .words
            .iter()
            .map(|entry| {
                (
                    entry.target().to_string(),
                    entry.reading().map(ToString::to_string),
                )
            })
            .collect()
    }

    /// 設定画面へ渡す累積実績。
    ///
    /// 日付をまたいで最初に読まれた時点で当日分を 0 に戻す。保存は次の
    /// 貼り付け成功時に行うため、ここではファイル I/O をしない。
    pub(crate) fn stats(&self) -> Stats {
        let today = stats::local_date();
        let mut current = lock(&self.stats);
        if current.roll_day(&today) {
            debug!("統計の当日分をリセットしました: {today}");
        }
        current.clone()
    }

    /// 貼り付けに成功した 1 発話を加算し、writer へ保存を依頼する。
    fn record_paste(&self, chars: u64) {
        if chars == 0 {
            return;
        }
        let today = stats::local_date();
        let (snapshot, seq) = {
            let mut current = lock(&self.stats);
            current.record(chars, &today);
            let seq = self.persistence.next_stats_seq();
            (current.clone(), seq)
        };
        self.persistence.enqueue_stats(seq, snapshot);
    }

    /// 設定画面へ渡す認識履歴 (新しい順)。
    pub(crate) fn history(&self) -> Vec<HistoryEntry> {
        lock(&self.history).entries.clone()
    }

    /// 認識テキストを履歴へ追加し、writer へ保存を依頼する。
    fn record_history(&self, text: &str, model: &str) {
        if text.is_empty() {
            return;
        }
        let (snapshot, seq) = {
            let mut current = lock(&self.history);
            current.record(HistoryEntry {
                time: history::local_datetime(),
                text: text.to_string(),
                model: model.to_string(),
            });
            let seq = self.persistence.next_history_seq();
            (current.clone(), seq)
        };
        self.note_content_change();
        self.persistence.enqueue_history(seq, snapshot);
    }

    /// 履歴を全件削除し、writer へ保存を依頼する。
    ///
    /// 古い認識結果の保存が後から届いても、世代番号で適用されない。
    pub(crate) fn clear_history(&self) -> Result<(), String> {
        let (snapshot, seq) = {
            let mut current = lock(&self.history);
            current.clear();
            let seq = self.persistence.next_history_seq();
            (current.clone(), seq)
        };
        self.note_content_change();
        self.persistence.enqueue_history(seq, snapshot);
        Ok(())
    }

    /// 設定画面の「コピー」など、貼り付け以外のテキスト書き込み。
    pub(crate) fn copy_text_to_clipboard(&self, text: &str) -> Result<(), String> {
        let _ = self.clipboard.begin_write();
        self.clipboard.write_text(text)
    }

    /// 履歴・辞書など UI キャッシュに関わる内容の世代番号。
    pub(crate) fn content_revision(&self) -> u64 {
        self.content_revision.load(Ordering::SeqCst)
    }

    fn note_content_change(&self) {
        self.content_revision.fetch_add(1, Ordering::SeqCst);
    }

    /// 現在のセルフアップデート状態。
    pub(crate) fn update_state(&self) -> crate::update::UpdateState {
        lock(&self.update).clone()
    }

    /// 更新状態を書き換える。
    pub(crate) fn update_mut<R>(
        &self,
        change: impl FnOnce(&mut crate::update::UpdateState) -> R,
    ) -> R {
        change(&mut lock(&self.update))
    }

    /// 更新確認/適用を開始できるか。既に実行中なら false。
    pub(crate) fn begin_update(&self) -> bool {
        self.update_busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// 更新確認/適用の終了を通知する。
    pub(crate) fn end_update(&self) {
        self.update_busy.store(false, Ordering::SeqCst);
    }

    /// 状態機械に合わせて表示状態を揃える。
    fn settle_visual(&self) {
        let state = lock(&self.state).state();
        self.set_visual(match state {
            AppState::Recording => VisualState::Recording,
            AppState::Processing => VisualState::Processing,
            AppState::Pasting => VisualState::Pasting,
            AppState::Idle => VisualState::Idle,
        });
    }

    /// ホットキー押下。辞書の更新をワーカーへ通知し、長押し/2回押しを
    /// 判定して録音を始める。
    fn on_press(&self) {
        let _input = lock(&self.input);
        self.on_press_locked();
    }

    fn on_press_locked(&self) {
        // ファイル I/O はフックコールバック内で行わない。ここでは
        // ワーカーへ通知するだけで、読み込みは別スレッドが担う。
        self.request_dictionary_check();

        let now = Instant::now();
        self.poll_hybrid_at(now);
        let config = self.snapshot();
        let recording = lock(&self.state).state() == AppState::Recording;
        let pending_deadline = lock(&self.pending_tap).as_ref().map(|tap| tap.deadline);
        let outcome = lock(&self.hybrid).on_press(now, recording, pending_deadline);

        match outcome {
            PressOutcome::Start => {
                *lock(&self.pending_tap) = None;
                let position = lock(&self.ring).position();
                let pre_roll_samples =
                    (config.sample_rate as u64 * config.pre_roll_ms as u64) / config::MS_PER_SECOND;
                let start_sample = position.saturating_sub(pre_roll_samples);
                let repeat_guard = Duration::from_millis(config.repeat_guard_ms as u64);
                let started = lock(&self.state).begin_recording(now, repeat_guard, start_sample);
                if started {
                    info!("● 録音開始");
                    self.set_visual(VisualState::Recording);
                    self.request_preview_start(start_sample);
                    if config.sound_start {
                        sound::play(config.sound_theme, sound::Cue::Start, config.sound_volume);
                    }
                } else {
                    debug!("キーリピート/直後の再押下を無視");
                }
            }
            PressOutcome::ContinueToggle => {
                *lock(&self.pending_tap) = None;
                info!("● 2回押し: トグル録音を継続");
                self.set_visual(VisualState::Recording);
            }
            PressOutcome::StopToggle => {
                *lock(&self.pending_tap) = None;
                let position = lock(&self.ring).position();
                info!("■ 2回押し: 録音終了");
                self.stop_recording_at(now, position, &config);
            }
            PressOutcome::Ignore => {}
        }
    }

    /// ホットキー離下。長押しなら録音を確定し、短押しなら2回押し待ちへ入る。
    fn on_release(&self) {
        let _input = lock(&self.input);
        let now = Instant::now();
        let config = self.snapshot();
        let position = lock(&self.ring).position();
        let recording = lock(&self.state).state() == AppState::Recording;
        let cancelled = lock(&self.state).is_cancelled();
        let outcome = lock(&self.hybrid).on_release(now, recording);

        match outcome {
            HybridRelease::Ignore => {}
            HybridRelease::Stop => {
                *lock(&self.pending_tap) = None;
                self.stop_recording_at(now, position, &config);
            }
            HybridRelease::Pending(_) if cancelled => {
                // Esc 済みの短押しは2回押し待ちに入らず、その場で破棄する。
                *lock(&self.pending_tap) = None;
                self.stop_recording_at(now, position, &config);
            }
            HybridRelease::Pending(deadline) => {
                *lock(&self.pending_tap) = Some(PendingTap {
                    deadline,
                    released_at: now,
                    position,
                });
                debug!("短押し: 2回押し待ち (300ms)");
            }
        }
    }

    /// 2回押し待ちの期限を確認する。UI の 50ms ティックから呼ぶ。
    pub(crate) fn poll_hybrid(&self) {
        let _input = lock(&self.input);
        self.poll_hybrid_at(Instant::now());
    }

    /// 2回押し待ちが期限切れなら短押しとして録音を確定する。
    fn poll_hybrid_at(&self, now: Instant) {
        let pending = {
            let mut guard = lock(&self.pending_tap);
            match *guard {
                Some(tap) if now >= tap.deadline => {
                    *guard = None;
                    Some(tap)
                }
                _ => None,
            }
        };
        let Some(pending) = pending else {
            return;
        };
        if lock(&self.hybrid).toggle_active() {
            return;
        }
        let config = self.snapshot();
        if lock(&self.state).state() == AppState::Recording {
            debug!("短押し: 2回押し待ちを確定");
            self.stop_recording_at(pending.released_at, pending.position, &config);
        }
    }

    /// 録音を終了し、状態機械の判定結果をログとワーカーへ渡す。
    fn stop_recording_at(&self, now: Instant, position: u64, config: &Config) {
        let tail_samples =
            (config.sample_rate as u64 * config.tail_grace_ms as u64) / config::MS_PER_SECOND;
        let min_duration = Duration::from_millis(config.min_duration_ms as u64);
        let outcome = lock(&self.state).release(now, tail_samples, position, min_duration);
        match outcome {
            ReleaseOutcome::Ignored => {}
            ReleaseOutcome::Cancelled(duration) => {
                self.request_preview_stop();
                self.set_visual(VisualState::Idle);
                info!(
                    "× 破棄: Esc によるキャンセル ({:.2} 秒)",
                    duration.as_secs_f64()
                );
            }
            ReleaseOutcome::TooShort(duration) => {
                self.request_preview_stop();
                self.set_visual(VisualState::Idle);
                info!(
                    "× 破棄: 録音が短すぎます ({:.0} ms < {} ms)",
                    duration.as_secs_f64() * config::MS_PER_SECOND_F64,
                    config.min_duration_ms
                );
            }
            ReleaseOutcome::Captured {
                start_sample,
                end_sample,
                duration,
            } => {
                self.set_visual(VisualState::Processing);
                info!("■ 録音終了: {:.2} 秒", duration.as_secs_f64());
                let job = Job::Utterance(Utterance {
                    start_sample,
                    end_sample,
                    released_at: now,
                    target: win::foreground_window(),
                });
                if self.tx.send(job).is_err() {
                    warn!("推論ワーカーが停止しています");
                    lock(&self.state).abort();
                    self.set_visual(VisualState::Idle);
                }
            }
        }
    }

    /// Esc。トグル録音は確定し、長押し中なら破棄する。
    fn on_cancel(&self) {
        let _input = lock(&self.input);
        let now = Instant::now();
        let config = self.snapshot();
        let toggle = lock(&self.hybrid).toggle_active();
        let pending = lock(&self.pending_tap).take();

        if toggle {
            lock(&self.hybrid).end_toggle();
            let position = lock(&self.ring).position();
            info!("Esc: トグル録音を終了してペースト");
            self.stop_recording_at(now, position, &config);
            return;
        }

        if pending.is_some() {
            lock(&self.hybrid).cancel_pending();
            if lock(&self.state).discard_recording() {
                self.request_preview_stop();
                self.set_visual(VisualState::Idle);
                info!("× 破棄: 2回押し待ちを Esc でキャンセル");
            }
            return;
        }

        if lock(&self.state).cancel() {
            self.request_preview_stop();
            self.set_visual(VisualState::Idle);
            info!("× キャンセル (Esc)");
        }
    }

    /// ワーカーへエンジン再初期化を依頼する。
    fn request_reconfigure(&self) {
        self.engine_ready.store(false, Ordering::SeqCst);
        self.engine_building.store(true, Ordering::SeqCst);
        if self.tx.send(Job::Reconfigure).is_err() {
            self.engine_building.store(false, Ordering::SeqCst);
        }
    }

    /// 辞書・ホットワードの更新時刻を見て、変わっていれば再読み込みする。
    fn reload_if_changed(&self) {
        let current = FileMtimes::read();
        let mut mtimes = lock(&self.mtimes);
        let mut dictionaries_changed = false;

        if current.replacements != mtimes.replacements {
            let external = text::load_external_replacements(Path::new(text::REPLACEMENTS_PATH));
            let count = external.len();
            lock(&self.dicts).external = external;
            mtimes.replacements = text::file_mtime_ns(Path::new(text::REPLACEMENTS_PATH));
            dictionaries_changed = true;
            info!("ホットリロード: 置換辞書を再読み込み ({count}件)");
        }

        if current.words != mtimes.words {
            let words = text::load_words(Path::new(text::WORDS_PATH));
            let count = words.len();
            lock(&self.dicts).words = words;
            mtimes.words = text::file_mtime_ns(Path::new(text::WORDS_PATH));
            dictionaries_changed = true;
            info!("ホットリロード: 単語辞書を再読み込み ({count}件)");
        }

        if dictionaries_changed {
            self.rebuild_formatter();
            self.note_content_change();
        }

        if current.hotwords != mtimes.hotwords {
            mtimes.hotwords = text::file_mtime_ns(Path::new(text::HOTWORDS_PATH));
            let count = text::count_hotwords(Path::new(text::HOTWORDS_PATH));
            info!(
                "ホットリロード: hotwords.txt を検出しましたが、\
                 現行エンジンは未対応のため反映しません ({count}単語)"
            );
        }
    }

    /// ライブプレビューを開始するようワーカーへ通知する。
    fn request_preview_start(&self, start_sample: u64) {
        // 設定が OFF のときにジョブを積まない。録音中に ON へ変えても
        // 次の発話から有効になる (プレビューは発話単位)。
        if !self.snapshot().live_preview {
            return;
        }
        if self.tx.send(Job::PreviewStart { start_sample }).is_err() {
            debug!("ライブプレビューを開始できません (ワーカー停止)");
        }
    }

    /// ライブプレビューを破棄するようワーカーへ通知する。
    fn request_preview_stop(&self) {
        if self.tx.send(Job::PreviewStop).is_err() {
            debug!("ライブプレビューを停止できません (ワーカー停止)");
        }
    }

    /// 辞書ファイルの更新確認をワーカーへ通知する。
    ///
    /// ホットキーのフックコールバックから呼ばれるため、ここでは送信だけを
    /// 行い、ファイルの読み込みはワーカーへ委ねる。
    fn request_dictionary_check(&self) {
        if self.tx.send(Job::CheckDictionaries).is_err() {
            debug!("辞書の更新確認を通知できません (ワーカー停止)");
        }
    }

    /// 辞書と設定から整形器を作り直す。
    fn rebuild_formatter(&self) {
        let config = self.snapshot();
        let formatter = {
            let dicts = lock(&self.dicts);
            let auto = lock(&self.auto_dict).replacements();
            build_formatter(&config, &auto, &dicts.external, &dicts.words)
        };
        *lock(&self.formatter) = formatter;
    }
}

/// 組み込み置換と外部辞書を合成して整形器を構築する。
fn build_formatter(
    config: &Config,
    auto: &[(String, String)],
    external: &[(String, String)],
    words: &[WordEntry],
) -> TextFormatter {
    let manual: Vec<(String, String)> = config
        .replacements
        .iter()
        .chain(external.iter())
        .cloned()
        .collect();
    let replacements = auto_dict::merge_replacements(auto, &manual, words);
    TextFormatter::new(
        &replacements,
        words,
        config.fuzzy_threshold,
        config.fuzzy,
        config.remove_tags,
        config.remove_ja_spaces,
    )
}

/// Push-to-Talk アプリ本体。
///
/// 生成時にワーカースレッドを起動し、`run()` で設定画面とトレイを含む
/// イベントループへ入る。
pub(crate) struct App {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    auto_dict_worker: Option<JoinHandle<()>>,
    persistence_worker: Option<JoinHandle<()>>,
    telemetry_worker: Option<JoinHandle<()>>,
    ring: Arc<Mutex<RingBuffer>>,
    level: Arc<AtomicU32>,
    capture: Option<AudioCapture>,
    capture_error: Option<String>,
}

impl App {
    /// ワーカーを起動する。`engine` の所有権はワーカーへ移る。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        config: Config,
        engine: Option<Engine>,
        engine_error: Option<String>,
        ring: Arc<Mutex<RingBuffer>>,
        level: Arc<AtomicU32>,
        xruns: Arc<AtomicU64>,
        capture: Option<AudioCapture>,
        capture_error: Option<String>,
        hotwords_supported: bool,
    ) -> Result<Self, String> {
        let (tx, rx) = channel();
        let engine_ready = engine.is_some();
        let (persistence, persistence_worker) = PersistQueue::start()?;
        let clipboard = match ClipboardRestore::start() {
            Ok(clipboard) => clipboard,
            Err(exc) => {
                persistence.shutdown();
                let _ = persistence_worker.join();
                return Err(exc);
            }
        };
        let (telemetry, telemetry_worker) = Telemetry::start_from_env();
        let (auto_dict_tx, auto_dict_rx) = channel();
        let shared = Shared::new(
            config,
            Arc::clone(&ring),
            xruns,
            tx,
            hotwords_supported,
            engine_ready,
            engine_error,
            persistence,
            clipboard,
            telemetry,
            auto_dict_tx,
        );
        let monitor_shared = Arc::clone(&shared);
        let auto_dict_worker = match thread::Builder::new()
            .name("BAREVOICEJP-auto-dict".to_string())
            .spawn(move || uia_watch::run_monitor(monitor_shared, auto_dict_rx))
        {
            Ok(handle) => Some(handle),
            Err(exc) => {
                warn!("自動辞書の監視スレッドを開始できません: {exc}");
                None
            }
        };
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("voice-input-worker".to_string())
            .spawn(move || worker_loop(worker_shared, engine, rx))
            .map_err(|exc| format!("推論ワーカーを開始できません: {exc}"))?;
        Ok(Self {
            shared,
            worker: Some(worker),
            auto_dict_worker,
            persistence_worker: Some(persistence_worker),
            telemetry_worker,
            ring,
            level,
            capture,
            capture_error,
        })
    }

    /// ワーカーと UI が共有する状態。
    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// マイク入力レベル (UI が毎ティック読む)。所有権は増やさない。
    pub(crate) fn level(&self) -> &Arc<AtomicU32> {
        &self.level
    }

    /// マイクを開けなかった理由。開けていれば `None`。
    pub(crate) fn capture_error(&self) -> Option<&str> {
        self.capture_error.as_deref()
    }

    /// マイクを開き直す。既存のリングバッファとレベルは再利用する。
    ///
    /// デバイス切替直後は旧ストリームの解放が完了しておらず、開き直しに
    /// 失敗することがあるため、短い間隔で数回再試行する。
    pub(crate) fn restart_capture(&mut self, config: &Config) -> Result<(), String> {
        self.capture = None;
        self.level.store(0.0f32.to_bits(), Ordering::Relaxed);
        let mut last_error = None;
        for attempt in 0..3 {
            match AudioCapture::start(config, Arc::clone(&self.ring), Arc::clone(&self.level)) {
                Ok(capture) => {
                    self.capture = Some(capture);
                    self.capture_error = None;
                    return Ok(());
                }
                Err(exc) => {
                    last_error = Some(exc);
                    if attempt < 2 {
                        thread::sleep(Duration::from_millis(140));
                    }
                }
            }
        }
        let exc = last_error.unwrap_or_else(|| "マイクを開けませんでした".to_string());
        self.capture_error = Some(exc.clone());
        Err(exc)
    }

    /// 設定画面の変更を反映する (必要ならエンジンを再初期化)。
    pub(crate) fn apply_config(&self, config: Config) {
        if let Some(capture) = &self.capture {
            capture.set_tuning(config.input_gain);
        }
        self.shared.update_config(config);
    }

    /// スライダー操作中のゲインを保存せず即座に反映する。
    pub(crate) fn preview_audio_tuning(&self, input_gain: f32) {
        if let Some(capture) = &self.capture {
            capture.set_tuning(input_gain);
        }
    }

    /// モデル変更後にエンジンを作り直す。
    pub(crate) fn reconfigure(&self) {
        self.shared.request_reconfigure();
    }

    /// 2回押し待ちの期限を確認する (UI ティックから呼ぶ)。
    pub(crate) fn poll_hybrid(&self) {
        self.shared.poll_hybrid();
    }

    /// 辞書ファイルを即座に再読み込みする。
    pub(crate) fn reload_dictionaries(&self) {
        self.shared.reload_dictionaries();
    }

    /// ワーカーとマイクを停止する。UI 終了時に一度だけ呼ぶ。
    pub(crate) fn shutdown(&mut self) {
        self.capture = None;
        // 終了フラグを先に立て、キューに残っている推論・再初期化・貼り付けを
        // 実行せずワーカーを終了させる。
        self.shared.shutting_down.store(true, Ordering::SeqCst);
        let _ = self.shared.tx.send(Job::Shutdown);
        self.shared.stop_auto_dict_watch();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self.auto_dict_worker.take() {
            let _ = worker.join();
        }
        self.shared.telemetry.shutdown();
        if let Some(worker) = self.telemetry_worker.take() {
            let _ = worker.join();
        }
        self.shared.clipboard.shutdown();
        self.shared.persistence.shutdown();
        if let Some(worker) = self.persistence_worker.take() {
            let _ = worker.join();
        }
        info!("終了します...");
        crate::logging::flush();
    }

    /// キーボードフックを設置し、設定画面のイベントループへ入る。
    pub(crate) fn run(mut self) -> ! {
        let config = self.shared.snapshot();
        let hotkey = match win::parse_hotkey(&config.hotkey) {
            Ok(hotkey) => hotkey,
            Err(exc) => {
                error!("{exc}");
                self.shutdown();
                std::process::exit(1);
            }
        };

        let press_shared = Arc::clone(&self.shared);
        let release_shared = Arc::clone(&self.shared);
        let cancel_shared = Arc::clone(&self.shared);
        let handler = win::HookHandler::new(
            hotkey,
            Box::new(move || press_shared.on_press()),
            Box::new(move || release_shared.on_release()),
            Box::new(move || cancel_shared.on_cancel()),
        );

        let _guard = match win::install(handler) {
            Ok(guard) => guard,
            Err(exc) => {
                error!("{exc}");
                self.shutdown();
                std::process::exit(1);
            }
        };

        info!(
            "準備完了: ホットキー={} / キャンセル=Esc / トレイから設定を開けます",
            config.hotkey
        );
        crate::ui::run(self)
    }
}

/// 推論・貼り付けを直列化するワーカーループ。
///
/// ライブプレビュー中は `recv_timeout` で次の再推論時刻まで待ち、タイムアウト
/// したときだけ未確定区間を推論する。キー離しの `Utterance` は待ちを即座に
/// 中断するため、待機中のプレビュー推論が最終推論を遅らせることはない。
/// (実行中の ONNX 推論だけは中断できない。区間長を 10 秒に制限して、
/// その待ち時間を抑える。)
fn worker_loop(shared: Arc<Shared>, mut engine: Option<Engine>, rx: Receiver<Job>) {
    let mut preview: Option<PreviewSession> = None;
    // VAD セッションは発話をまたいで再利用し、provider / sample_rate が
    // 変わったときだけ作り直す。
    let mut vad_pool: Option<CachedVad> = None;
    loop {
        if shared.is_shutting_down() {
            break;
        }
        let job = match preview.as_ref() {
            Some(session) => {
                let wait = session.next_tick.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(job) => Some(job),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            None => match rx.recv() {
                Ok(job) => Some(job),
                Err(_) => break,
            },
        };

        if shared.is_shutting_down() {
            break;
        }
        match job {
            Some(Job::Shutdown) => break,
            Some(Job::Reconfigure) => {
                if let Some(session) = preview.take() {
                    release_preview(Some(session), &mut vad_pool);
                    debug!("ライブプレビューを中断してエンジンを再初期化します");
                }
                shared.clear_preview();
                shared.engine_building.store(true, Ordering::SeqCst);
                let config = shared.snapshot();
                engine = shared.set_engine_result(Engine::build(&config));
            }
            Some(Job::PreviewStart { start_sample }) => {
                shared.clear_preview();
                release_preview(preview.take(), &mut vad_pool);
                preview = start_preview(&shared, engine.as_ref(), start_sample, &mut vad_pool);
            }
            Some(Job::PreviewStop) => {
                shared.clear_preview();
                if let Some(session) = preview.take() {
                    debug!(
                        "ライブプレビューを終了 (プレビュー推論 {} 回)",
                        session.decodes
                    );
                    release_preview(Some(session), &mut vad_pool);
                }
            }
            Some(Job::CheckDictionaries) => shared.reload_if_changed(),
            Some(Job::Utterance(item)) => {
                shared.clear_preview();
                let preview_summary = if let Some(session) = preview.take() {
                    info!(
                        "ライブプレビュー: キー離しで中断 (プレビュー推論 {} 回) → 最終推論へ",
                        session.decodes
                    );
                    let summary = PreviewSummary {
                        vad_ms: session.vad_ms,
                        decodes: session.decodes,
                    };
                    release_preview(Some(session), &mut vad_pool);
                    Some(summary)
                } else {
                    None
                };
                match engine.as_ref() {
                    Some(engine) => process(engine, &shared, &item, preview_summary),
                    None => {
                        warn!(
                            "モデルが未準備のため推論できません。設定画面からダウンロードしてください。"
                        );
                        lock(&shared.state).abort();
                        shared.settle_visual();
                    }
                }
            }
            None => {
                let keep = match (preview.as_mut(), engine.as_ref()) {
                    (Some(session), Some(engine)) => preview_tick(session, engine, &shared),
                    _ => false,
                };
                if !keep {
                    shared.clear_preview();
                    release_preview(preview.take(), &mut vad_pool);
                }
            }
        }
    }
}

/// VAD を再生成するかどうかを決める設定。
#[derive(Clone, Debug, PartialEq, Eq)]
struct VadKey {
    provider: String,
    sample_rate: u32,
}

impl VadKey {
    fn from_config(config: &Config) -> Self {
        Self {
            provider: config.provider.clone(),
            sample_rate: config.sample_rate,
        }
    }
}

/// 発話をまたいで保持する VAD ハンドル。
struct CachedVad {
    key: VadKey,
    vad: Vad,
}

/// 発話中にライブプレビューが積み上げた計測値。
#[derive(Clone, Copy, Debug, Default)]
struct PreviewSummary {
    vad_ms: f64,
    decodes: u32,
}

/// ライブプレビューの 1 セッション。
struct PreviewSession {
    vad: Vad,
    vad_key: VadKey,
    /// VAD に最初に渡したサンプルのリングバッファ上の絶対位置。
    base_sample: u64,
    /// VAD へ渡し終えた位置。
    fed_sample: u64,
    /// 未確定区間の先頭 (絶対位置)。
    segment_start: u64,
    /// 次に再推論する時刻。
    next_tick: Instant,
    /// 最後に部分推論した終端位置。新しい音声が無いティックを飛ばす。
    last_decode_end: u64,
    agreement: LocalAgreement,
    /// VAD で確定したフレーズの連結。
    finalized: String,
    /// 最後にログへ出した内容。変化したときだけ出力する。
    last: Option<PreviewSnapshot>,
    /// プレビュー推論の回数。
    decodes: u32,
    /// 直近のプレビュー推論時間 (ms) の指数移動平均。
    infer_ema_ms: f64,
    /// プレビュー中の VAD 処理に要した累積時間 (ms)。
    vad_ms: f64,
}

impl PreviewSession {
    fn new(vad: Vad, vad_key: VadKey, start_sample: u64) -> Self {
        Self {
            vad,
            vad_key,
            base_sample: start_sample,
            fed_sample: start_sample,
            segment_start: start_sample,
            next_tick: Instant::now(),
            last_decode_end: start_sample,
            agreement: LocalAgreement::default(),
            finalized: String::new(),
            last: None,
            decodes: 0,
            infer_ema_ms: 0.0,
            vad_ms: 0.0,
        }
    }

    fn record_infer(&mut self, infer_ms: f64) {
        if self.infer_ema_ms <= 0.0 {
            self.infer_ema_ms = infer_ms;
        } else {
            self.infer_ema_ms = self.infer_ema_ms * 0.65 + infer_ms * 0.35;
        }
    }
}

/// 終了したセッションの VAD を次の発話用に保管する。
fn release_preview(session: Option<PreviewSession>, pool: &mut Option<CachedVad>) {
    if let Some(session) = session {
        let PreviewSession { vad, vad_key, .. } = session;
        *pool = Some(CachedVad { key: vad_key, vad });
    }
}

/// ライブプレビューを開始する。対象外モデル・無効設定なら `None`。
fn start_preview(
    shared: &Shared,
    engine: Option<&Engine>,
    start_sample: u64,
    vad_pool: &mut Option<CachedVad>,
) -> Option<PreviewSession> {
    let config = shared.snapshot();
    if !config.live_preview {
        return None;
    }
    if !config::supports_live_preview(&config.model) {
        debug!(
            "ライブプレビューは {} では使用しません (SenseVoice / ReazonSpeech / Kanaria v1.0 のみ)",
            config.model
        );
        return None;
    }
    if engine.is_none() {
        debug!("ライブプレビューを開始できません (推論エンジン未準備)");
        return None;
    }
    let key = VadKey::from_config(&config);
    let cached = match vad_pool.take() {
        Some(cached) if cached.key == key => Some(cached.vad),
        _ => None,
    };
    let vad = match cached {
        Some(vad) => {
            vad.reset();
            debug!("VAD セッションを再利用します");
            Ok(vad)
        }
        None => Vad::create(&config),
    };
    match vad {
        Ok(vad) => {
            info!(
                "ライブプレビュー開始 ({} Hz, 無音 {} ms で区間確定)",
                config.sample_rate,
                (crate::vad::MIN_SILENCE_SECONDS as f64 * config::MS_PER_SECOND_F64) as u32
            );
            Some(PreviewSession::new(vad, key, start_sample))
        }
        Err(exc) => {
            warn!("ライブプレビューを開始できません: {exc}");
            None
        }
    }
}

fn infer_ceil_ms(infer_ms: f64) -> u64 {
    if infer_ms.is_finite() && infer_ms > 0.0 {
        infer_ms.ceil() as u64
    } else {
        0
    }
}

/// 推論が遅いほど未確定区間の上限を短くし、再推論の計算量を抑える。
fn adaptive_partial_window_seconds(infer_ms: f64, max_seconds: f32) -> f32 {
    if !infer_ms.is_finite() || infer_ms <= config::PREVIEW_INFER_BUDGET_MS {
        return max_seconds;
    }
    let scale = (config::PREVIEW_INFER_BUDGET_MS / infer_ms).clamp(0.0, 1.0) as f32;
    let min_seconds = config::PREVIEW_MIN_PARTIAL_SECONDS.min(max_seconds);
    (max_seconds * scale).clamp(min_seconds, max_seconds)
}

/// 前回の推論時間に応じて次の部分推論までの間隔を広げる。
fn adaptive_preview_interval_ms(infer_ms: f64) -> u64 {
    config::PREVIEW_INTERVAL_MS
        .max(infer_ceil_ms(infer_ms).saturating_add(config::PREVIEW_INFER_COOLDOWN_MS))
}

/// 推論時間に見合うだけの新規音声が届くまで部分推論を待つ。
fn partial_min_new_samples(sample_rate: u32, infer_ms: f64) -> u64 {
    let required_ms = config::PREVIEW_MIN_NEW_AUDIO_MS.max(infer_ceil_ms(infer_ms));
    (u64::from(sample_rate) * required_ms / config::MS_PER_SECOND).max(1)
}

/// 1 ティック分のプレビュー更新。継続するなら `true`。
fn preview_tick(session: &mut PreviewSession, engine: &Engine, shared: &Shared) -> bool {
    let tick_started = Instant::now();
    let config = shared.snapshot();
    if !config.live_preview || !config::supports_live_preview(&config.model) {
        debug!("ライブプレビューを停止 (設定またはモデルが変更されました)");
        return false;
    }

    let position = lock(&shared.ring).position();
    if position < session.fed_sample {
        warn!("リングバッファがリセットされたためライブプレビューを停止します");
        return false;
    }

    let vad_started = Instant::now();
    feed_vad(session, &shared.ring, position);
    session.vad_ms += vad_started.elapsed().as_secs_f64() * config::MS_PER_SECOND_F64;

    // 無音が来ないまま区間が長引いた場合の安全弁。推論が遅いときは
    // 未確定区間の上限を縮め、確定済み VAD セグメント中心の更新へ寄せる。
    let window_seconds =
        adaptive_partial_window_seconds(session.infer_ema_ms, config::PREVIEW_MAX_SECONDS);
    let max_samples = (config.sample_rate as f32 * window_seconds) as u64;
    if session.vad.detected() && position.saturating_sub(session.segment_start) > max_samples {
        debug!(
            "ライブプレビュー: 区間が {:.1} 秒を超えたため強制確定",
            window_seconds
        );
        session.vad.flush();
    }

    let finalized = finalize_segments(session, engine, shared, &config, &shared.ring);

    // 未確定プレフィックスの再デコードは、確定セグメントを処理したティック
    // では行わず、推論時間に見合う新規音声が届いたときだけ実行する。
    let min_new_samples = partial_min_new_samples(config.sample_rate, session.infer_ema_ms);
    if !finalized
        && session.vad.detected()
        && position > session.segment_start
        && position.saturating_sub(session.last_decode_end) >= min_new_samples
    {
        let audio =
            crate::audio::read_from_ring(shared.ring.as_ref(), session.segment_start, position);
        // 短すぎる断片はノイズや無音なので推論しない (約 200ms)。
        let min_samples = (config.sample_rate / 5) as usize;
        if audio.len() >= min_samples {
            let prepared = crate::audio::trim_and_pad(
                &audio,
                config.sample_rate,
                config::TRIM_FRAME_MS,
                config::INFERENCE_PAD_MS,
                config::TRIM_SILENCE_RMS_THRESHOLD,
            );
            let started = Instant::now();
            let raw = engine.transcribe(&prepared);
            let infer_ms = started.elapsed().as_secs_f64() * config::MS_PER_SECOND_F64;
            session.decodes += 1;
            session.record_infer(infer_ms);
            let hypothesis = format_preview(shared, &raw);
            let partial = session.agreement.update(&hypothesis);
            publish_preview(session, shared, &config, partial, infer_ms);
            session.last_decode_end = position;
        }
    }

    // 推論が遅い場合は間隔を広げ、ワーカーが最終推論を待たせ続けないようにする。
    session.next_tick =
        tick_started + Duration::from_millis(adaptive_preview_interval_ms(session.infer_ema_ms));
    true
}

/// リングバッファの未処理分を VAD へ渡す。
fn feed_vad(session: &mut PreviewSession, ring: &Arc<Mutex<RingBuffer>>, position: u64) {
    // VAD は任意長を受け付けるが、コールバックを細かく刻みすぎない程度に分ける。
    const FEED_SAMPLES: u64 = 3_200; // 16kHz で 200ms
    while session.fed_sample < position {
        let end = (session.fed_sample + FEED_SAMPLES).min(position);
        let chunk = crate::audio::read_from_ring(ring.as_ref(), session.fed_sample, end);
        if chunk.is_empty() {
            break;
        }
        session.vad.accept(&chunk);
        session.fed_sample = end;
    }
}

/// VAD が確定した区間を取り出し、認識して確定テキストへ連結する。
fn finalize_segments(
    session: &mut PreviewSession,
    engine: &Engine,
    shared: &Shared,
    config: &Config,
    ring: &Arc<Mutex<RingBuffer>>,
) -> bool {
    let mut decoded = false;
    while let Some(segment) = session.vad.next_segment() {
        let samples = segment.samples();
        if samples.is_empty() {
            continue;
        }
        // VAD の区間末尾は実際の発話終端より少し前 (無音を待つ分) になる。
        // 推論には区間末尾から VAD の無音確定時間ぶんだけ末尾を足す。
        // この範囲は必ず無音なので、次のフレーズの頭を混ぜずに済む。
        // 複数区間が溜まっているときは、最後の 1 つだけ無音パディングを付ける。
        let segment_end = session.base_sample + segment.start() + samples.len() as u64;
        let has_more = !session.vad.empty();
        let silence_pad =
            (config.sample_rate as f64 * crate::vad::MIN_SILENCE_SECONDS as f64) as u64;
        let end = if has_more {
            segment_end
        } else {
            (segment_end + silence_pad).min(session.fed_sample)
        };
        let start = session.segment_start;
        let window = if end > start {
            crate::audio::read_from_ring(ring.as_ref(), start, end)
        } else {
            Vec::new()
        };
        let audio: &[f32] = if window.is_empty() { samples } else { &window };
        let seconds = audio.len() as f64 / config.sample_rate as f64;
        let prepared = crate::audio::trim_and_pad(
            audio,
            config.sample_rate,
            config::TRIM_FRAME_MS,
            config::INFERENCE_PAD_MS,
            config::TRIM_SILENCE_RMS_THRESHOLD,
        );
        let started = Instant::now();
        let raw = engine.transcribe(&prepared);
        let infer_ms = started.elapsed().as_secs_f64() * config::MS_PER_SECOND_F64;
        session.decodes += 1;
        session.record_infer(infer_ms);
        decoded = true;
        let text = format_preview(shared, &raw);
        let chars = text.chars().count();
        if !text.is_empty() {
            session.finalized.push_str(&text);
        }
        // 推論した範囲の末尾までを確定済みとして次の部分推論の先頭を進める。
        session.segment_start = session.segment_start.max(end);
        session.last_decode_end = session.last_decode_end.min(session.segment_start);
        session.agreement.reset();
        // 区間確定直後は、表示も確定テキストだけに揃える。
        let snapshot = PreviewSnapshot {
            committed: session.finalized.clone(),
            tentative: String::new(),
        };
        if snapshot.is_empty() {
            shared.clear_preview();
            session.last = None;
        } else {
            shared.set_preview(snapshot.clone());
            session.last = Some(snapshot);
        }

        if config.preview_log_text {
            debug!(
                "プレビュー: フレーズ確定 {chars} 文字 (区間 {seconds:.2}s, 推論 {infer_ms:.0} ms) 「{text}」"
            );
        } else {
            debug!(
                "プレビュー: フレーズ確定 {chars} 文字 (区間 {seconds:.2}s, 推論 {infer_ms:.0} ms)"
            );
        }
    }
    decoded
}

/// 確定済み + 今回の LocalAgreement をまとめ、変化があればログへ出す。
fn publish_preview(
    session: &mut PreviewSession,
    shared: &Shared,
    config: &Config,
    partial: PreviewSnapshot,
    infer_ms: f64,
) {
    let mut committed = String::with_capacity(session.finalized.len() + partial.committed.len());
    committed.push_str(&session.finalized);
    committed.push_str(&partial.committed);
    let snapshot = PreviewSnapshot {
        committed,
        tentative: partial.tentative,
    };

    if snapshot.is_empty() {
        shared.clear_preview();
        session.last = None;
        return;
    }
    if session.last.as_ref() == Some(&snapshot) {
        return;
    }
    shared.set_preview(snapshot);
    let snapshot = shared.preview_snapshot();
    let committed_chars = snapshot.committed.chars().count();
    let tentative_chars = snapshot.tentative.chars().count();
    if config.preview_log_text {
        debug!(
            "プレビュー: 確定[{committed_chars}] 「{}」 / 仮[{tentative_chars}] 「{}」 (推論 {infer_ms:.0} ms)",
            snapshot.committed, snapshot.tentative
        );
    } else {
        debug!(
            "プレビュー: 確定 {committed_chars} 文字 / 仮 {tentative_chars} 文字 (推論 {infer_ms:.0} ms)"
        );
    }
    session.last = Some(snapshot);
}

/// プレビュー用に既存の整形パイプラインを通す。
fn format_preview(shared: &Shared, raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    // プレビューはキャッシュ済みの読みだけを使い、重い IME 参照で詰まらせない。
    lock(&shared.formatter)
        .format_cached_ime(raw)
        .trim()
        .to_string()
}

fn rms_of(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32).sqrt()
}

/// 1 発話を推論し、整形してアクティブウィンドウへ貼り付ける。
fn process(engine: &Engine, shared: &Shared, item: &Utterance, preview: Option<PreviewSummary>) {
    if shared.is_shutting_down() {
        debug!("終了中のため最終推論を中断");
        lock(&shared.state).abort();
        shared.settle_visual();
        return;
    }
    let config = shared.snapshot();
    debug!(
        "最終推論を開始 (キーを離してから {:.0} ms)",
        item.released_at.elapsed().as_secs_f64() * config::MS_PER_SECOND_F64
    );
    // デバイスバッファの遅れを考慮し、tail 分が届くまで少し待つ。
    let deadline = Instant::now() + Duration::from_millis(config::WORKER_WAIT_TIMEOUT_MS);
    loop {
        let position = lock(&shared.ring).position();
        if position >= item.end_sample || Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(config::WORKER_POLL_INTERVAL_MS));
    }

    if shared.is_shutting_down() {
        debug!("終了中のため音声切り出しを中断");
        lock(&shared.state).abort();
        shared.settle_visual();
        return;
    }
    let raw_audio =
        crate::audio::read_from_ring(shared.ring.as_ref(), item.start_sample, item.end_sample);
    let model_name = models::model_name(&config.model);
    let mut event = UtteranceEvent::new(
        model_name.to_string(),
        config.num_threads,
        config.highpass,
        config.sample_rate,
    );
    event.live_preview = config.live_preview;
    event.preview_decodes = preview.map(|summary| summary.decodes).unwrap_or(0);
    event.vad_ms = preview.map(|summary| summary.vad_ms).unwrap_or(0.0);
    event.xruns = shared.xruns.load(Ordering::Relaxed);
    if raw_audio.is_empty() {
        warn!("音声データを取得できませんでした");
        shared.telemetry.emit(event, None, None, config.sample_rate);
        lock(&shared.state).abort();
        shared.settle_visual();
        return;
    }
    if event.xruns > 0 {
        debug!("オーディオ xruns: {}", event.xruns);
    }

    let sample_rate = config.sample_rate;
    let captured_seconds = raw_audio.len() as f64 / sample_rate as f64;
    event.raw_samples = raw_audio.len() as u64;
    event.raw_peak = raw_audio
        .iter()
        .fold(0.0f32, |acc, sample| acc.max(sample.abs()));
    event.raw_rms = rms_of(&raw_audio);
    event.gate_passed = event.raw_rms >= crate::audio::auto_cut_threshold_rms();
    if event.raw_peak < config::SILENCE_PEAK_THRESHOLD {
        warn!("マイク入力がほぼ無音です (デバイス設定を確認してください)");
    }

    let wants_wav = shared.telemetry.wants_wav();
    let raw_wav = wants_wav.then(|| raw_audio.clone());
    let preprocess_started = Instant::now();
    let processed_audio = crate::audio::trim_and_pad(
        &raw_audio,
        sample_rate,
        config::TRIM_FRAME_MS,
        config::INFERENCE_PAD_MS,
        config::TRIM_SILENCE_RMS_THRESHOLD,
    );
    event.preprocess_ms = preprocess_started.elapsed().as_secs_f64() * config::MS_PER_SECOND_F64;
    event.processed_samples = processed_audio.len() as u64;
    event.reduction_ratio = if event.raw_samples > 0 {
        1.0 - event.processed_samples as f64 / event.raw_samples as f64
    } else {
        0.0
    };
    event.processed_rms = rms_of(&processed_audio);
    let processed_wav = wants_wav.then(|| processed_audio.clone());

    let started = Instant::now();
    let raw_text = engine.transcribe(&processed_audio);
    event.asr_ms = started.elapsed().as_secs_f64() * config::MS_PER_SECOND_F64;
    if shared.is_shutting_down() {
        info!("終了中のため認識結果を破棄します");
        lock(&shared.state).abort();
        shared.settle_visual();
        return;
    }
    info!(
        "推論時間: {:.1} ms (モデル={}, 音声 {:.2} 秒, RMS {:.4})",
        event.asr_ms, config.model, captured_seconds, event.processed_rms
    );
    // 認識結果そのものはログへ残さない (音声内容の漏えいを防ぐ)。
    event.raw_chars = raw_text.chars().count();
    debug!("生の認識結果: {} 文字", event.raw_chars);

    let ime_before = ime::counters();
    let format_started = Instant::now();
    let formatted = lock(&shared.formatter).format(&raw_text);
    event.format_ms = format_started.elapsed().as_secs_f64() * config::MS_PER_SECOND_F64;
    let ime_after = ime::counters();
    event.ime_hits = ime_after.hits - ime_before.hits;
    event.ime_misses = ime_after.misses - ime_before.misses;
    event.ime_skipped = ime_after.skipped - ime_before.skipped;
    event.ime_ms = ime_after.lookup_ms - ime_before.lookup_ms;
    if shared.telemetry.include_text() {
        event.raw_text = Some(raw_text.clone());
        event.text = Some(formatted.clone());
    }

    if formatted.is_empty() {
        info!("認識結果: (空) — ペーストしません");
        shared
            .telemetry
            .emit(event, raw_wav, processed_wav, config.sample_rate);
        lock(&shared.state).abort();
        shared.settle_visual();
        return;
    }
    let chars = stats::char_count(&formatted);
    event.chars = chars as usize;
    info!("認識結果: {chars} 文字 (本文はログに残しません)");

    lock(&shared.state).begin_pasting();
    shared.settle_visual();
    let paste_started = Instant::now();
    let paste_report = paste(
        &config,
        &formatted,
        item.released_at,
        item.target,
        &shared.clipboard,
        &shared.shutting_down,
    );
    event.paste_ms = paste_started.elapsed().as_secs_f64() * config::MS_PER_SECOND_F64;
    event.release_to_paste_ms =
        item.released_at.elapsed().as_secs_f64() * config::MS_PER_SECOND_F64;
    event.pasted = paste_report.pasted;
    event.clipboard_retries = paste_report.retries;
    event.clipboard_write_failed = paste_report.write_failed;
    event.clipboard_foreground_changed = paste_report.foreground_changed;
    event.clipboard_restore_scheduled = paste_report.restore_scheduled;
    event.clipboard_fallback = paste_report.write_failed || paste_report.restore_skipped;
    lock(&shared.state).finish_pasting();
    shared.settle_visual();
    // 履歴と統計のディスク書き込みは貼り付け完了後に writer へ渡す。
    shared.record_history(&formatted, model_name);
    if paste_report.pasted {
        // 貼り付けが成立した発話だけを実績に数える。
        shared.record_paste(chars);
        shared.notify_pasted_for_auto_dict(item.target, &formatted);
    }
    shared
        .telemetry
        .emit(event, raw_wav, processed_wav, config.sample_rate);
    if paste_report.pasted && config.sound_finish {
        sound::play(config.sound_theme, sound::Cue::Finish, config.sound_volume);
    }
}

/// 貼り付け処理の結果とクリップボード復旧の状況。
struct PasteReport {
    pasted: bool,
    write_failed: bool,
    foreground_changed: bool,
    restore_skipped: bool,
    restore_scheduled: bool,
    retries: u64,
}

/// クリップボードへ格納し、Ctrl+V を 1 回送る。
///
/// `restore_clipboard` が有効なら貼り付け後に元の内容へ戻す。
fn paste(
    config: &Config,
    text: &str,
    released_at: Instant,
    target: usize,
    clipboard: &ClipboardRestore,
    shutting_down: &AtomicBool,
) -> PasteReport {
    win::reset_clipboard_retries();
    let mut report = PasteReport {
        pasted: false,
        write_failed: false,
        foreground_changed: false,
        restore_skipped: false,
        restore_scheduled: false,
        retries: 0,
    };
    if shutting_down.load(Ordering::SeqCst) {
        debug!("終了中のため貼り付けを中断");
        return report;
    }
    // 以前の復元予約は新しい貼り付けで無効にする。
    let generation = clipboard.begin_write();
    let original = if config.restore_clipboard {
        match clipboard.read_text_snapshot() {
            Ok(original) => original,
            Err(exc) => {
                warn!("クリップボードの退避をスキップ: {exc}");
                report.restore_skipped = true;
                None
            }
        }
    } else {
        None
    };

    if let Err(exc) = clipboard.write_text(text) {
        error!("クリップボードへ書き込めません: {exc}");
        report.write_failed = true;
        // 書き込みに失敗したときは、退避した元の内容を戻す。
        if let Some(original) = original.as_deref()
            && let Err(exc) = clipboard.write_text(original)
        {
            warn!("退避したクリップボードを復元できません: {exc}");
        }
        report.retries = win::clipboard_retry_count();
        return report;
    }

    // 推論中にユーザーが別のウィンドウへ切り替えた場合、そのまま Ctrl+V を
    // 送ると意図しないアプリへ文章を注入してしまう。録音終了時の前面
    // ウィンドウが変わっていたら送信せず、クリップボードにだけ残す。
    thread::sleep(Duration::from_millis(config.paste_delay_ms as u64));
    if shutting_down.load(Ordering::SeqCst) {
        debug!("終了中のため Ctrl+V を送りません");
        report.retries = win::clipboard_retry_count();
        return report;
    }
    if win::foreground_window() != target {
        warn!(
            "貼り付け先のウィンドウが変わったため Ctrl+V を送りません\
             （認識結果はクリップボードに残しました）"
        );
        report.foreground_changed = true;
        report.retries = win::clipboard_retry_count();
        return report;
    }
    let paste_ok = match win::send_ctrl_v() {
        Ok(()) => {
            info!(
                "ペースト完了 (キーを離してから {:.0} ms)",
                released_at.elapsed().as_secs_f64() * config::MS_PER_SECOND_F64
            );
            true
        }
        Err(exc) => {
            error!("SendInput による Ctrl+V 送信に失敗しました: {exc}");
            false
        }
    };

    if config.restore_clipboard {
        if !paste_ok {
            warn!("貼り付けに失敗したため、認識結果をクリップボードに残します");
        } else if let Some(original) = original {
            let delay = Duration::from_millis(config.clipboard_restore_delay_ms as u64);
            clipboard.schedule_restore(generation, original, delay);
            report.restore_scheduled = true;
            debug!("クリップボードの復元を予約しました");
        } else {
            debug!("復元対象のテキストが無いためクリップボードを維持します");
        }
    }
    report.pasted = paste_ok;
    report.retries = win::clipboard_retry_count();
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_preview_window_shrinks_with_inference_time() {
        let max = 10.0f32;
        assert!((adaptive_partial_window_seconds(0.0, max) - max).abs() < 1e-6);
        assert!((adaptive_partial_window_seconds(140.0, max) - max).abs() < 1e-6);
        assert!((adaptive_partial_window_seconds(280.0, max) - 5.0).abs() < 1e-6);
        assert!(
            (adaptive_partial_window_seconds(1_000.0, max) - config::PREVIEW_MIN_PARTIAL_SECONDS)
                .abs()
                < 1e-6
        );
    }

    #[test]
    fn preview_interval_and_new_audio_scale_with_inference_time() {
        assert_eq!(
            adaptive_preview_interval_ms(0.0),
            config::PREVIEW_INTERVAL_MS
        );
        assert_eq!(
            adaptive_preview_interval_ms(100.0),
            config::PREVIEW_INTERVAL_MS
        );
        assert_eq!(
            adaptive_preview_interval_ms(300.0),
            300 + config::PREVIEW_INFER_COOLDOWN_MS
        );
        assert_eq!(partial_min_new_samples(16_000, 0.0), 1_600);
        assert_eq!(partial_min_new_samples(16_000, 300.0), 4_800);
    }

    #[test]
    fn vad_key_changes_only_for_stream_layout_settings() {
        let mut config = Config::default();
        let base = VadKey::from_config(&config);
        config.num_threads = config::MAX_NUM_THREADS;
        assert_eq!(base, VadKey::from_config(&config));
        config.provider = "directml".to_string();
        assert_ne!(base, VadKey::from_config(&config));
        let config = Config {
            sample_rate: 24_000,
            ..Config::default()
        };
        assert_ne!(base, VadKey::from_config(&config));
    }

    #[test]
    fn shutdown_skips_queued_utterance_and_keeps_state() {
        let (tx, rx) = channel();
        let ring = Arc::new(Mutex::new(RingBuffer::new(16_000)));
        let (persistence, persistence_worker) = PersistQueue::start().expect("永続化");
        let clipboard = ClipboardRestore::start().expect("クリップボード復元");
        let shared = Shared::new(
            Config::default(),
            ring,
            Arc::new(AtomicU64::new(0)),
            tx.clone(),
            false,
            true,
            None,
            persistence,
            clipboard,
            Telemetry::disabled(),
            channel().0,
        );
        let now = Instant::now();
        assert!(lock(&shared.state).begin_recording(now, Duration::ZERO, 0));
        assert!(matches!(
            lock(&shared.state).release(
                now + Duration::from_millis(200),
                0,
                3_200,
                Duration::from_millis(50)
            ),
            ReleaseOutcome::Captured { .. }
        ));
        assert_eq!(lock(&shared.state).state(), AppState::Processing);

        shared.shutting_down.store(true, Ordering::SeqCst);
        let worker_shared = Arc::clone(&shared);
        let worker = thread::spawn(move || worker_loop(worker_shared, None, rx));
        tx.send(Job::Utterance(Utterance {
            start_sample: 0,
            end_sample: 3_200,
            released_at: now + Duration::from_millis(200),
            target: 0,
        }))
        .expect("utterance");
        tx.send(Job::Shutdown).expect("shutdown");
        worker.join().expect("worker join");

        // 終了フラグが立っていれば、キュー済みの発話を処理せず状態を触らない。
        assert_eq!(lock(&shared.state).state(), AppState::Processing);
        shared.persistence.shutdown();
        let _ = persistence_worker.join();
        shared.clipboard.shutdown();
    }

    #[test]
    fn shutdown_joins_auto_dict_monitor() {
        let ring = Arc::new(Mutex::new(RingBuffer::new(16_000)));
        let config = Config {
            auto_dictionary: true,
            ..Config::default()
        };
        let mut app = App::new(
            config,
            None,
            Some("テスト用に未初期化".to_string()),
            ring,
            Arc::new(AtomicU32::new(0)),
            Arc::new(AtomicU64::new(0)),
            None,
            None,
            false,
        )
        .expect("App を作成できない");
        assert!(app.auto_dict_worker.is_some());
        app.shutdown();
        assert!(app.worker.is_none());
        assert!(
            app.auto_dict_worker.is_none(),
            "自動辞書の監視スレッドが残っている"
        );
        assert!(app.persistence_worker.is_none());
        assert!(app.telemetry_worker.is_none());
    }

    #[test]
    fn paste_is_cancelled_while_shutting_down() {
        let clipboard = ClipboardRestore::start().expect("クリップボード復元");
        let shutting_down = AtomicBool::new(true);
        let report = paste(
            &Config::default(),
            "text",
            Instant::now(),
            0,
            &clipboard,
            &shutting_down,
        );
        assert!(!report.pasted);
        assert!(!report.write_failed);
        clipboard.shutdown();
    }

    /// 実モデルと VAD で、部分推論 → フレーズ確定まで進むこと。
    ///
    /// `target/<profile>/deps/` に同梱 DLL を置き、`--ignored` で実行する。
    #[test]
    #[ignore = "実モデルと sherpa-onnx DLL が必要"]
    fn preview_tracks_partial_and_finalized_text() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let model_dir = root.join("models/sherpa-onnx-zipformer-ja-reazonspeech-2024-08-01");
        let config = Config {
            model: "reazonspeech".to_string(),
            reazonspeech_model_dir: model_dir.clone(),
            live_preview: true,
            ..Config::default()
        };
        let engine = Engine::build(&config).expect("ReazonSpeech を初期化");
        let samples = read_wav(&model_dir.join("test_wavs/2.wav"));

        let ring = Arc::new(Mutex::new(RingBuffer::new(samples.len().max(1))));
        let (tx, _rx) = channel();
        let (persistence, _persistence_worker) = PersistQueue::start().expect("永続化");
        let clipboard = ClipboardRestore::start().expect("クリップボード復元");
        let shared = Shared::new(
            config.clone(),
            Arc::clone(&ring),
            Arc::new(AtomicU64::new(0)),
            tx,
            false,
            true,
            None,
            persistence,
            clipboard,
            Telemetry::disabled(),
            channel().0,
        );
        let vad = Vad::create_with_model(&config, &root.join("assets/silero_vad.onnx"))
            .expect("VAD を初期化");
        let mut session = PreviewSession::new(vad, VadKey::from_config(&config), 0);

        // 100ms ずつ音声を積み、約 190ms ごとに再推論する。
        let block = 1_600;
        let mut max_partial_chars = 0;
        let mut saw_committed = false;
        let mut saw_tentative = false;
        let total_blocks = samples.len().div_ceil(block);
        for (index, chunk) in samples.chunks(block).enumerate() {
            lock(&ring).push(chunk);
            if index % 3 == 2 || index + 1 == total_blocks {
                assert!(
                    preview_tick(&mut session, &engine, &shared),
                    "プレビューが途中で停止した"
                );
                if let Some(snapshot) = &session.last {
                    max_partial_chars = max_partial_chars.max(
                        snapshot.committed.chars().count() + snapshot.tentative.chars().count(),
                    );
                    saw_committed |= !snapshot.committed.is_empty();
                    saw_tentative |= !snapshot.tentative.is_empty();
                }
            }
        }

        // 末尾の区間を確定させる。
        session.vad.flush();
        assert!(preview_tick(&mut session, &engine, &shared));

        assert!(max_partial_chars > 0, "仮テキストが一度も出ていない");
        assert!(saw_committed, "確定部分が一度も出ていない");
        assert!(saw_tentative, "仮部分が一度も出ていない");
        assert!(!session.finalized.is_empty(), "VAD 区間が確定していない");
        let live = shared.preview_snapshot();
        assert!(!live.is_empty(), "共有プレビューが空のまま");
        assert!(
            live.committed.ends_with(&session.finalized),
            "確定テキストが共有状態へ反映されていない"
        );
        assert!(session.segment_start > 0, "区間の先頭が進んでいない");
        assert!(session.decodes > 0);
    }

    /// 16-bit PCM の WAV を f32 へ変換する。
    fn read_wav(path: &Path) -> Vec<f32> {
        let bytes = std::fs::read(path).unwrap_or_else(|exc| panic!("{}: {exc}", path.display()));
        read_wav_from_bytes(&bytes)
    }

    fn read_wav_from_bytes(bytes: &[u8]) -> Vec<f32> {
        assert_eq!(&bytes[0..4], b"RIFF");
        let mut offset = 12;
        while offset + 8 <= bytes.len() {
            let id = &bytes[offset..offset + 4];
            let size =
                u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
            let start = offset + 8;
            if id == b"data" {
                return bytes[start..start + size]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|[lo, hi]| i16::from_le_bytes([*lo, *hi]) as f32 / 32768.0)
                    .collect();
            }
            offset = start + size + (size & 1);
        }
        panic!("data チャンクが見つかりません");
    }
}
