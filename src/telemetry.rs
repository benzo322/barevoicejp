//! 1 発話ごとの計測ログ (JSONL) と任意 WAV 保存。
//!
//! 環境変数で明示的に有効化したときだけ動く。書き込みは専用スレッドへ
//! 依頼し、推論ワーカーや貼り付け経路をブロックしない。
//!
//! - `BAREVOICEJP_METRICS_LOG` : JSONL の出力先パス
//! - `BAREVOICEJP_METRICS_TEXT` : `1` のとき認識テキスト本文も記録
//! - `BAREVOICEJP_METRICS_WAV_DIR` : 前処理前後の WAV を保存するディレクトリ

use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

fn env_flag(name: &str) -> bool {
    match std::env::var(name) {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 1 発話の計測結果。認識本文はオプトイン時だけ埋める。
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct UtteranceEvent {
    pub(crate) timestamp: String,
    pub(crate) timestamp_ms: u64,
    pub(crate) model: String,
    pub(crate) num_threads: i32,
    pub(crate) highpass: bool,
    pub(crate) sample_rate: u32,
    pub(crate) live_preview: bool,
    pub(crate) preview_decodes: u32,
    pub(crate) raw_samples: u64,
    pub(crate) processed_samples: u64,
    pub(crate) reduction_ratio: f64,
    pub(crate) raw_peak: f32,
    pub(crate) raw_rms: f32,
    pub(crate) processed_rms: f32,
    pub(crate) gate_passed: bool,
    pub(crate) vad_ms: f64,
    pub(crate) preprocess_ms: f64,
    pub(crate) asr_ms: f64,
    pub(crate) format_ms: f64,
    pub(crate) ime_hits: u64,
    pub(crate) ime_misses: u64,
    pub(crate) ime_skipped: u64,
    pub(crate) ime_ms: f64,
    pub(crate) paste_ms: f64,
    pub(crate) release_to_paste_ms: f64,
    pub(crate) pasted: bool,
    pub(crate) clipboard_retries: u64,
    pub(crate) clipboard_fallback: bool,
    pub(crate) clipboard_write_failed: bool,
    pub(crate) clipboard_foreground_changed: bool,
    pub(crate) clipboard_restore_scheduled: bool,
    pub(crate) xruns: u64,
    pub(crate) raw_chars: usize,
    pub(crate) chars: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) raw_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) text: Option<String>,
}

impl UtteranceEvent {
    pub(crate) fn new(model: String, num_threads: i32, highpass: bool, sample_rate: u32) -> Self {
        Self {
            timestamp: crate::history::local_datetime(),
            timestamp_ms: unix_millis(),
            model,
            num_threads,
            highpass,
            sample_rate,
            ..Self::default()
        }
    }
}

enum TelemetryJob {
    Event(Box<UtteranceEvent>),
    Wav {
        seq: u64,
        sample_rate: u32,
        raw: Option<Vec<f32>>,
        processed: Option<Vec<f32>>,
    },
    Shutdown,
}

/// 非同期テレメトリ writer へのハンドル。
pub(crate) struct Telemetry {
    tx: Option<Sender<TelemetryJob>>,
    sequence: AtomicU64,
    include_text: bool,
    wav_dir: Option<PathBuf>,
}

impl Telemetry {
    /// テスト用: 環境変数を読まず完全に無効の状態にする。
    #[cfg(test)]
    pub(crate) fn disabled() -> Arc<Self> {
        Arc::new(Self {
            tx: None,
            sequence: AtomicU64::new(0),
            include_text: false,
            wav_dir: None,
        })
    }

    /// 環境変数から有効化状態を決める。無効ならスレッドを起動しない。
    pub(crate) fn start_from_env() -> (Arc<Self>, Option<JoinHandle<()>>) {
        let log_path = env_path("BAREVOICEJP_METRICS_LOG");
        let include_text = env_flag("BAREVOICEJP_METRICS_TEXT");
        let wav_dir = env_path("BAREVOICEJP_METRICS_WAV_DIR").and_then(|dir| {
            if let Err(exc) = fs::create_dir_all(&dir) {
                crate::warn!(
                    "計測 WAV ディレクトリを作成できません ({}): {exc}",
                    dir.display()
                );
                None
            } else {
                Some(dir)
            }
        });
        if log_path.is_none() && wav_dir.is_none() {
            return (
                Arc::new(Self {
                    tx: None,
                    sequence: AtomicU64::new(0),
                    include_text,
                    wav_dir: None,
                }),
                None,
            );
        }
        let (tx, rx) = channel();
        let wav_dir_thread = wav_dir.clone();
        let spawned = thread::Builder::new()
            .name("BAREVoiceJP-telemetry".to_string())
            .spawn(move || telemetry_loop(rx, log_path, wav_dir_thread));
        let handle = match spawned {
            Ok(handle) => Some(handle),
            Err(exc) => {
                crate::warn!("計測 writer スレッドを開始できません: {exc}");
                None
            }
        };
        let tx = handle.as_ref().map(|_| tx);
        (
            Arc::new(Self {
                tx,
                sequence: AtomicU64::new(0),
                include_text,
                wav_dir,
            }),
            handle,
        )
    }

    pub(crate) fn include_text(&self) -> bool {
        self.include_text
    }

    pub(crate) fn wants_wav(&self) -> bool {
        self.wav_dir.is_some() && self.tx.is_some()
    }

    /// 1 発話分のイベントと、有効なら前処理前後の音声を writer へ渡す。
    pub(crate) fn emit(
        &self,
        event: UtteranceEvent,
        raw: Option<Vec<f32>>,
        processed: Option<Vec<f32>>,
        sample_rate: u32,
    ) {
        let Some(tx) = &self.tx else {
            return;
        };
        if self.wav_dir.is_some() && (raw.is_some() || processed.is_some()) {
            let seq = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = tx.send(TelemetryJob::Wav {
                seq,
                sample_rate,
                raw,
                processed,
            });
        }
        let _ = tx.send(TelemetryJob::Event(Box::new(event)));
    }

    pub(crate) fn shutdown(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(TelemetryJob::Shutdown);
        }
    }
}

fn telemetry_loop(rx: Receiver<TelemetryJob>, log_path: Option<PathBuf>, wav_dir: Option<PathBuf>) {
    let mut log = match log_path {
        Some(path) => match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => Some(BufWriter::new(file)),
            Err(exc) => {
                crate::warn!("計測ログを開けません ({}): {exc}", path.display());
                None
            }
        },
        None => None,
    };
    while let Ok(job) = rx.recv() {
        match job {
            TelemetryJob::Event(event) => {
                let Some(writer) = log.as_mut() else {
                    continue;
                };
                match serde_json::to_string(&event) {
                    Ok(line) => {
                        if let Err(exc) = writeln!(writer, "{line}").and_then(|()| writer.flush()) {
                            crate::warn!("計測ログを書き込めません: {exc}");
                        }
                    }
                    Err(exc) => crate::warn!("計測イベントを JSON 化できません: {exc}"),
                }
            }
            TelemetryJob::Wav {
                seq,
                sample_rate,
                raw,
                processed,
            } => {
                let Some(dir) = wav_dir.as_deref() else {
                    continue;
                };
                if let Some(samples) = raw
                    && let Err(exc) = write_utterance_wav(dir, seq, "raw", &samples, sample_rate)
                {
                    crate::warn!("計測 WAV を保存できません: {exc}");
                }
                if let Some(samples) = processed
                    && let Err(exc) =
                        write_utterance_wav(dir, seq, "processed", &samples, sample_rate)
                {
                    crate::warn!("計測 WAV を保存できません: {exc}");
                }
            }
            TelemetryJob::Shutdown => break,
        }
    }
    if let Some(writer) = log.as_mut() {
        let _ = writer.flush();
    }
}

fn write_utterance_wav(
    dir: &Path,
    seq: u64,
    kind: &str,
    samples: &[f32],
    sample_rate: u32,
) -> Result<(), String> {
    let path = dir.join(format!("utterance-{seq:06}-{kind}.wav"));
    write_pcm16_wav(&path, samples, sample_rate)
}

/// f32 音声を 16-bit PCM mono WAV として書き出す。
pub(crate) fn write_pcm16_wav(
    path: &Path,
    samples: &[f32],
    sample_rate: u32,
) -> Result<(), String> {
    let data_len = samples.len() * 2;
    let mut bytes = Vec::with_capacity(44 + data_len);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    let byte_rate = sample_rate.saturating_mul(2);
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data_len as u32).to_le_bytes());
    for sample in samples {
        let value = if sample.is_finite() {
            (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16
        } else {
            0
        };
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    fs::write(path, bytes).map_err(|exc| format!("{}: {exc}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn event_json_omits_text_unless_enabled() {
        let mut event = UtteranceEvent::new("ReazonSpeech".to_string(), 2, true, 16_000);
        event.raw_samples = 100;
        event.processed_samples = 50;
        event.reduction_ratio = 0.5;
        let line = serde_json::to_string(&event).expect("json");
        assert!(!line.contains("\"text\":"), "{line}");
        assert!(line.contains("\"model\":\"ReazonSpeech\""), "{line}");

        event.raw_text = Some("元の認識結果".to_string());
        event.text = Some("整形結果".to_string());
        let line = serde_json::to_string(&event).expect("json");
        assert!(line.contains("整形結果"), "{line}");
    }

    #[test]
    fn worker_writes_jsonl_and_wav_pair() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "barevoicejp-telemetry-worker-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        let log_path = dir.join("metrics.jsonl");
        let wav_dir = dir.join("wavs");
        fs::create_dir_all(&wav_dir).expect("wav dir");

        let (tx, rx) = channel();
        let wav_dir_for_worker = wav_dir.clone();
        let worker = thread::spawn(move || {
            telemetry_loop(rx, Some(log_path), Some(wav_dir_for_worker));
        });
        let telemetry = Telemetry {
            tx: Some(tx),
            sequence: AtomicU64::new(0),
            include_text: false,
            wav_dir: Some(wav_dir),
        };
        assert!(telemetry.wants_wav());
        let mut event = UtteranceEvent::new("ReazonSpeech".to_string(), 4, true, 16_000);
        event.asr_ms = 12.5;
        telemetry.emit(event, Some(vec![0.5; 4]), Some(vec![0.25; 2]), 16_000);
        telemetry.shutdown();
        worker.join().expect("join");

        let lines = fs::read_to_string(dir.join("metrics.jsonl")).expect("log");
        let line = lines.lines().next().expect("line");
        let parsed: serde_json::Value = serde_json::from_str(line).expect("json");
        assert_eq!(parsed["model"], "ReazonSpeech");
        assert_eq!(parsed["num_threads"], 4);
        assert!(parsed.get("text").is_none(), "本文が既定で保存された");
        assert!(dir.join("wavs/utterance-000001-raw.wav").is_file());
        assert!(dir.join("wavs/utterance-000001-processed.wav").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_pcm16_wav_with_valid_header() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "barevoicejp-telemetry-{}-{unique}.wav",
            std::process::id()
        ));
        let samples = [0.0f32, 0.5, -0.5, 1.5, -1.5];
        write_pcm16_wav(&path, &samples, 16_000).expect("write wav");
        let bytes = fs::read(&path).expect("read wav");
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        let data_len = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
        assert_eq!(data_len, samples.len() * 2);
        let values: Vec<i16> = bytes[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[lo, hi]| i16::from_le_bytes([*lo, *hi]))
            .collect();
        assert_eq!(values[0], 0);
        assert_eq!(values[1], 16384);
        assert_eq!(values[2], -16384);
        assert_eq!(values[3], i16::MAX);
        assert_eq!(values[4], i16::MIN + 1);
        let _ = fs::remove_file(&path);
    }
}
