//! sherpa-onnx C-API の最小 FFI バインディングと推論エンジン。
//!
//! `include/sherpa-onnx/c-api/c-api.h` の構造体レイアウトをそのまま写し、
//! SenseVoice / ReazonSpeech / Haas-ja / Kanaria (transducer) の
//! オフライン認識を扱う。

use std::ffi::{CStr, CString, c_char};
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::{self, Config};

/// 1 回の推論に渡す音声の最大長 (秒)。
///
/// ReazonSpeech (Zipformer) は約 30 秒までしか学習しておらず、20 秒を
/// 超えると末尾の語が欠け始める。境界の取りこぼしを抑えるため 15 秒で
/// 区切り、長い発話は分割して推論する。
const MAX_CHUNK_SECONDS: f32 = 15.0;
/// 静かな区間が見つからない場合に分割位置を探す範囲 (秒)。
const SPLIT_SEARCH_SECONDS: f32 = 2.0;
/// 分割位置を探すフレーム長 (秒)。
const SPLIT_FRAME_SECONDS: f32 = 0.02;
/// 1 チャンクの最小長 (秒)。短すぎる断片を作らない。
const MIN_CHUNK_SECONDS: f32 = 5.0;
/// 静かな区間が無いとき、チャンク間に持たせる重複音声 (秒)。
const SPLIT_OVERLAP_SECONDS: f32 = 1.0;
/// 無音とみなすフレーム RMS の相対しきい値 (ピークに対する比)。
const SILENCE_RELATIVE_RMS: f32 = 0.08;
/// 無音とみなすフレーム RMS の下限 (デジタル無音付近のノイズ対策)。
const SILENCE_MIN_RMS: f32 = 0.0005;
/// 分割点として採用する無音区間の最小長 (フレーム数、20ms フレームで 40ms)。
const SILENCE_MIN_FRAMES: usize = 2;
/// 次のチャンクの先頭に残す無音リード (秒)。語頭の立ち上がりを欠かさない。
const SPLIT_LEAD_SILENCE_SECONDS: f32 = 1.5;
/// オーバーラップ部分の文字列を重複除去するときの最大文字数。
const OVERLAP_MERGE_MAX_CHARS: usize = 32;
/// 前のチャンク末尾に残った語の途中形を捨てて一致を探す最大文字数。
const OVERLAP_MERGE_MAX_SKIP_CHARS: usize = 8;

// ---------------------------------------------------------------------------
// C-API 構造体 (フィールド順は c-api.h と完全に一致させる)
// ---------------------------------------------------------------------------
#[repr(C)]
struct SherpaOnnxFeatureConfig {
    sample_rate: i32,
    feature_dim: i32,
}

#[repr(C)]
struct SherpaOnnxOfflineTransducerModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
    joiner: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineParaformerModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineNemoEncDecCtcModelConfig {
    model: *const c_char,
}

/// Whisper はアプリからは廃止したが、C 構造体のレイアウトを保つため定義だけ残す。
#[repr(C)]
struct SherpaOnnxOfflineWhisperModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
    language: *const c_char,
    task: *const c_char,
    tail_paddings: i32,
    enable_token_timestamps: i32,
    enable_segment_timestamps: i32,
}

#[repr(C)]
struct SherpaOnnxOfflineTdnnModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineLMConfig {
    model: *const c_char,
    scale: f32,
}

#[repr(C)]
struct SherpaOnnxOfflineSenseVoiceModelConfig {
    model: *const c_char,
    language: *const c_char,
    use_itn: i32,
}

#[repr(C)]
struct SherpaOnnxOfflineMoonshineModelConfig {
    preprocessor: *const c_char,
    encoder: *const c_char,
    uncached_decoder: *const c_char,
    cached_decoder: *const c_char,
    merged_decoder: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineFireRedAsrModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineDolphinModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineZipformerCtcModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineCanaryModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
    src_lang: *const c_char,
    tgt_lang: *const c_char,
    use_pnc: i32,
}

#[repr(C)]
struct SherpaOnnxOfflineWenetCtcModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineOmnilingualAsrCtcModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineMedAsrCtcModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineFunASRNanoModelConfig {
    encoder_adaptor: *const c_char,
    llm: *const c_char,
    embedding: *const c_char,
    tokenizer: *const c_char,
    system_prompt: *const c_char,
    user_prompt: *const c_char,
    max_new_tokens: i32,
    temperature: f32,
    top_p: f32,
    seed: i32,
    language: *const c_char,
    itn: i32,
    hotwords: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineFireRedAsrCtcModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineQwen3ASRModelConfig {
    conv_frontend: *const c_char,
    encoder: *const c_char,
    decoder: *const c_char,
    tokenizer: *const c_char,
    max_total_len: i32,
    max_new_tokens: i32,
    temperature: f32,
    top_p: f32,
    seed: i32,
    hotwords: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineCohereTranscribeModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
    language: *const c_char,
    use_punct: i32,
    use_itn: i32,
}

#[repr(C)]
struct SherpaOnnxOfflineModelConfig {
    transducer: SherpaOnnxOfflineTransducerModelConfig,
    paraformer: SherpaOnnxOfflineParaformerModelConfig,
    nemo_ctc: SherpaOnnxOfflineNemoEncDecCtcModelConfig,
    /// 未使用。C 構造体のフィールド位置を合わせるためだけに保持する。
    whisper: SherpaOnnxOfflineWhisperModelConfig,
    tdnn: SherpaOnnxOfflineTdnnModelConfig,
    tokens: *const c_char,
    num_threads: i32,
    debug: i32,
    provider: *const c_char,
    model_type: *const c_char,
    modeling_unit: *const c_char,
    bpe_vocab: *const c_char,
    telespeech_ctc: *const c_char,
    sense_voice: SherpaOnnxOfflineSenseVoiceModelConfig,
    moonshine: SherpaOnnxOfflineMoonshineModelConfig,
    fire_red_asr: SherpaOnnxOfflineFireRedAsrModelConfig,
    dolphin: SherpaOnnxOfflineDolphinModelConfig,
    zipformer_ctc: SherpaOnnxOfflineZipformerCtcModelConfig,
    canary: SherpaOnnxOfflineCanaryModelConfig,
    wenet_ctc: SherpaOnnxOfflineWenetCtcModelConfig,
    omnilingual: SherpaOnnxOfflineOmnilingualAsrCtcModelConfig,
    medasr: SherpaOnnxOfflineMedAsrCtcModelConfig,
    funasr_nano: SherpaOnnxOfflineFunASRNanoModelConfig,
    fire_red_asr_ctc: SherpaOnnxOfflineFireRedAsrCtcModelConfig,
    qwen3_asr: SherpaOnnxOfflineQwen3ASRModelConfig,
    cohere_transcribe: SherpaOnnxOfflineCohereTranscribeModelConfig,
}

#[repr(C)]
struct SherpaOnnxHomophoneReplacerConfig {
    dict_dir: *const c_char,
    lexicon: *const c_char,
    rule_fsts: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineRecognizerConfig {
    feat_config: SherpaOnnxFeatureConfig,
    model_config: SherpaOnnxOfflineModelConfig,
    lm_config: SherpaOnnxOfflineLMConfig,
    decoding_method: *const c_char,
    max_active_paths: i32,
    hotwords_file: *const c_char,
    hotwords_score: f32,
    rule_fsts: *const c_char,
    rule_fars: *const c_char,
    blank_penalty: f32,
    hr: SherpaOnnxHomophoneReplacerConfig,
}

#[repr(C)]
struct SherpaOnnxOfflineRecognizer {
    _private: [u8; 0],
}

#[repr(C)]
struct SherpaOnnxOfflineStream {
    _private: [u8; 0],
}

/// `text` は先頭フィールドなので、この前方宣言だけでも安全に読める。
#[repr(C)]
struct SherpaOnnxOfflineRecognizerResult {
    text: *const c_char,
}

// シンボルは `crate::dll::api()` が実行時に解決する。静的インポートにすると
// プロセス起動時点で sherpa-onnx がロードされ、その時点で onnxruntime.dll の
// 名前解決が走ってしまう (`src/dll.rs` 参照)。

// ---------------------------------------------------------------------------
// RAII ハンドル
// ---------------------------------------------------------------------------
/// 認識器ハンドル。ドロップ時に必ず C API で破棄する。
struct Recognizer(*const SherpaOnnxOfflineRecognizer);

impl Recognizer {
    /// NULL をエラーへ変換し、成功時は所有権を保持する。
    fn from_raw(ptr: *const SherpaOnnxOfflineRecognizer) -> Result<Self, String> {
        if ptr.is_null() {
            Err("SherpaOnnxCreateOfflineRecognizer が NULL を返しました".to_string())
        } else {
            Ok(Self(ptr))
        }
    }

    fn as_ptr(&self) -> *const SherpaOnnxOfflineRecognizer {
        self.0
    }
}

impl Drop for Recognizer {
    fn drop(&mut self) {
        // SAFETY: `from_raw` が非 NULL を確認した所有ハンドルだけを保持する。
        if let Ok(api) = crate::dll::api() {
            unsafe {
                (api.destroy_offline_recognizer)(self.0.cast());
            }
        }
    }
}

// SAFETY: 認識器はワーカースレッドだけが使用する。C API のハンドルを
// 複数スレッドから同時に操作しない前提でスレッド間の移動を許可する。
unsafe impl Send for Recognizer {}

/// 1 発話分のオフラインストリーム。ドロップ時に破棄する。
struct StreamGuard(*const SherpaOnnxOfflineStream);

impl StreamGuard {
    /// ストリームを作成する。作成できなければ `None`。
    fn create(recognizer: *const SherpaOnnxOfflineRecognizer) -> Option<Self> {
        let api = crate::dll::api().ok()?;
        // SAFETY: recognizer は有効なハンドル。
        let ptr = unsafe { (api.create_offline_stream)(recognizer.cast()) };
        (!ptr.is_null()).then_some(Self(ptr.cast()))
    }
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        // SAFETY: `create` が非 NULL を確認したストリームのみ保持する。
        if let Ok(api) = crate::dll::api() {
            unsafe {
                (api.destroy_offline_stream)(self.0.cast());
            }
        }
    }
}

/// 認識結果スナップショット。ドロップ時に破棄する。
struct ResultGuard(*const SherpaOnnxOfflineRecognizerResult);

impl Drop for ResultGuard {
    fn drop(&mut self) {
        // SAFETY: 非 NULL の結果だけを保持する。
        if let Ok(api) = crate::dll::api() {
            unsafe {
                (api.destroy_result)(self.0.cast());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// エンジン
// ---------------------------------------------------------------------------
/// SenseVoice / ReazonSpeech / Haas-ja のオフライン認識エンジン。
pub(crate) struct Engine {
    recognizer: Recognizer,
    sample_rate: i32,
    hotwords_supported: bool,
}

impl Engine {
    /// 設定に応じてモデルを読み込み、認識器を初期化する。
    pub(crate) fn build(config: &Config) -> Result<Self, String> {
        // DLL が解決できなければモデルの有無より先にここで落とす。
        // 関数ポインタが無いまま進むと、どこで落ちるか分からないため。
        crate::dll::api()?;
        match config.model.as_str() {
            "sensevoice" => Self::sense_voice(config),
            "reazonspeech" => Self::reazonspeech(config),
            "haas-ja-v1.0" => Self::haas(config),
            "parakeet-ja" => Self::parakeet(config),
            "kanaria-v1.0" => Self::kanaria(config),
            other => Err(format!(
                "不明なモデル種別です: {other} \
                 (sensevoice / reazonspeech / haas-ja-v1.0 / parakeet-ja / kanaria-v1.0)"
            )),
        }
    }

    /// SenseVoice のホットワードが有効に初期化できたか。
    pub(crate) fn supports_hotwords(&self) -> bool {
        self.hotwords_supported
    }

    /// 16kHz / mono / float32 の波形を文字起こしする。
    ///
    /// モデルの上限 (約 30 秒) を超える音声は、無音に近い位置で分割して
    /// 個別に推論し、結果を連結する。分割位置は各チャンク末尾の直前
    /// [`SPLIT_SEARCH_SECONDS`] 秒から RMS が最小のフレームを選ぶ。
    pub(crate) fn transcribe(&self, samples: &[f32]) -> String {
        if samples.is_empty() {
            return String::new();
        }
        let sample_rate = self.sample_rate.max(1) as usize;
        let max_samples = (sample_rate as f32 * MAX_CHUNK_SECONDS) as usize;
        let min_samples = (sample_rate as f32 * MIN_CHUNK_SECONDS) as usize;
        // 上限ぎりぎりで切ると数秒の端数チャンクができ、そこで語が落ちる。
        // 端数が最小長を超える長さになってから分割する。
        if samples.len() <= max_samples + min_samples {
            return self.transcribe_once(samples);
        }

        let mut text = String::new();
        let mut start = 0;
        let mut chunks = 0;
        let mut merge_overlap = false;
        while start < samples.len() {
            let boundary = chunk_boundary(samples, start, max_samples, sample_rate);
            let part = self.transcribe_once(&samples[start..boundary.end]);
            if merge_overlap {
                merge_overlap_transcript(&mut text, &part);
            } else {
                append_transcript(&mut text, &part);
            }
            chunks += 1;
            if boundary.end >= samples.len() {
                break;
            }
            start = boundary.next_start;
            merge_overlap = boundary.overlap_speech;
        }
        crate::debug!(
            "長い音声を {chunks} 分割して推論 ({:.1} 秒)",
            samples.len() as f64 / sample_rate as f64
        );
        text
    }

    /// 1 チャンク分の波形を文字起こしする。
    fn transcribe_once(&self, samples: &[f32]) -> String {
        if samples.is_empty() {
            return String::new();
        }
        let Some(stream) = StreamGuard::create(self.recognizer.as_ptr()) else {
            crate::warn!("オフラインストリームを作成できませんでした");
            return String::new();
        };
        let Ok(api) = crate::dll::api() else {
            crate::warn!("sherpa-onnx の関数を解決できませんでした");
            return String::new();
        };
        let sample_count = i32::try_from(samples.len()).unwrap_or(i32::MAX);

        // SAFETY: recognizer / stream は有効で、samples は呼び出し中有効。
        unsafe {
            (api.accept_waveform)(
                stream.0.cast(),
                self.sample_rate,
                samples.as_ptr(),
                sample_count,
            );
            (api.decode)(self.recognizer.as_ptr().cast(), stream.0.cast());
        }

        // SAFETY: stream は有効。結果の所有権は ResultGuard が引き継ぐ。
        let raw_result = unsafe { (api.get_result)(stream.0.cast()) };
        if raw_result.is_null() {
            return String::new();
        }
        let result = ResultGuard(raw_result.cast());

        // SAFETY: 結果は有効。`text` は NUL 終端か NULL。
        let ptr = unsafe { (*result.0).text };
        if ptr.is_null() {
            String::new()
        } else {
            // SAFETY: 結果が生きている間だけ `text` を読む。
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        }
    }

    fn sense_voice(config: &Config) -> Result<Self, String> {
        let dir = config.model_dir_for("sensevoice");
        let (model, tokens) = resolve_sensevoice_files(&dir)?;
        crate::info!("SenseVoice モデル読み込み: {}", model.display());

        // SenseVoice は greedy_search 固定。sherpa-onnx は hotwords_file を
        // modified_beam_search と組み合わせた場合しか受け付けず、greedy_search
        // では初期化を拒否して NULL を返す。ホットワードは渡さない。
        if config.has_hotwords_file() {
            crate::debug!("hotwords.txt は SenseVoice (greedy_search) では使用しません");
        }
        let recognizer = create_sense_voice(config, &model, &tokens).map_err(|exc| {
            format!(
                "SenseVoice モデルの初期化に失敗しました: {}\n\
                 \x20 provider={} / num_threads={}\n\
                 \x20 詳細: {exc}",
                model.display(),
                config.provider,
                config.num_threads
            )
        })?;
        Ok(Self::finish(recognizer, config, false))
    }

    fn reazonspeech(config: &Config) -> Result<Self, String> {
        let dir = config.model_dir_for("reazonspeech");
        let (encoder, decoder, joiner, tokens) = resolve_reazonspeech_files(&dir)?;
        crate::info!(
            "ReazonSpeech モデル読み込み: {}",
            encoder.parent().unwrap_or(&dir).display()
        );
        let recognizer = create_transducer(
            config,
            &encoder,
            &decoder,
            &joiner,
            &tokens,
            None,
            config::FEATURE_DIM,
        )
        .map_err(|exc| {
            format!(
                "ReazonSpeech モデルの初期化に失敗しました: {}\n\
                 \x20 provider={} / num_threads={}\n\
                 \x20 詳細: {exc}",
                dir.display(),
                config.provider,
                config.num_threads
            )
        })?;
        crate::info!(
            "モデル準備完了 (ReazonSpeech / threads={}, provider={})",
            config.num_threads,
            config.provider
        );
        Ok(Self {
            recognizer,
            sample_rate: config.sample_rate as i32,
            hotwords_supported: false,
        })
    }

    fn haas(config: &Config) -> Result<Self, String> {
        let dir = config.model_dir_for("haas-ja-v1.0");
        let (encoder, decoder, joiner, tokens) = resolve_haas_files(&dir)?;
        crate::info!(
            "Haas-ja モデル読み込み: {}",
            encoder.parent().unwrap_or(&dir).display()
        );
        let recognizer = create_transducer(
            config,
            &encoder,
            &decoder,
            &joiner,
            &tokens,
            Some("nemo_transducer"),
            config::HAAS_FEATURE_DIM,
        )
        .map_err(|exc| {
            format!(
                "Haas-ja モデルの初期化に失敗しました: {}\n\
                 \x20 provider={} / num_threads={}\n\
                 \x20 詳細: {exc}",
                dir.display(),
                config.provider,
                config.num_threads
            )
        })?;
        crate::info!(
            "モデル準備完了 (Haas-ja / feature_dim={}, threads={}, provider={})",
            config::HAAS_FEATURE_DIM,
            config.num_threads,
            config.provider
        );
        Ok(Self {
            recognizer,
            sample_rate: config.sample_rate as i32,
            hotwords_supported: false,
        })
    }

    fn kanaria(config: &Config) -> Result<Self, String> {
        let dir = config.model_dir_for("kanaria-v1.0");
        let (encoder, decoder, joiner, tokens) = resolve_kanaria_files(&dir)?;
        crate::info!(
            "Kanaria v1.0 モデル読み込み: {}",
            encoder.parent().unwrap_or(&dir).display()
        );
        // Kanaria の encoder には model_type メタデータが無い。sherpa-onnx の
        // 自動判定は model_type 必須のため、transducer 実装を明示して回避する。
        let recognizer = create_transducer(
            config,
            &encoder,
            &decoder,
            &joiner,
            &tokens,
            Some("transducer"),
            config::FEATURE_DIM,
        )
        .map_err(|exc| {
            format!(
                "Kanaria v1.0 モデルの初期化に失敗しました: {}\n\
                 \x20 provider={} / num_threads={}\n\
                 \x20 詳細: {exc}",
                dir.display(),
                config.provider,
                config.num_threads
            )
        })?;
        crate::info!(
            "モデル準備完了 (Kanaria v1.0 / threads={}, provider={})",
            config.num_threads,
            config.provider
        );
        Ok(Self {
            recognizer,
            sample_rate: config.sample_rate as i32,
            hotwords_supported: false,
        })
    }

    fn parakeet(config: &Config) -> Result<Self, String> {
        let dir = config.model_dir_for("parakeet-ja");
        let (model, tokens) = resolve_nemo_ctc_files(&dir)?;
        crate::info!("Parakeet JA モデル読み込み: {}", model.display());
        let recognizer = create_nemo_ctc(config, &model, &tokens).map_err(|exc| {
            format!(
                "Parakeet JA モデルの初期化に失敗しました: {}\n\
                 \x20 provider={} / num_threads={}\n\
                 \x20 詳細: {exc}",
                dir.display(),
                config.provider,
                config.num_threads
            )
        })?;
        crate::info!(
            "モデル準備完了 (Parakeet JA / threads={}, provider={})",
            config.num_threads,
            config.provider
        );
        Ok(Self {
            recognizer,
            sample_rate: config.sample_rate as i32,
            hotwords_supported: false,
        })
    }

    fn finish(recognizer: Recognizer, config: &Config, hotwords_supported: bool) -> Self {
        crate::info!(
            "モデル準備完了 (SenseVoice / ITN={}, language={}, threads={}, provider={})",
            if config.use_itn { "on" } else { "off" },
            config.language,
            config.num_threads,
            config.provider
        );
        Self {
            recognizer,
            sample_rate: config.sample_rate as i32,
            hotwords_supported,
        }
    }
}

/// チャンク境界。`end` まで推論し、続きがあれば `next_start` から始める。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChunkBoundary {
    end: usize,
    next_start: usize,
    /// 次のチャンクが前のチャンクと発話音声を重ねているか。
    overlap_speech: bool,
}

/// `start` から始まるチャンクの終端と次の開始位置を返す。
///
/// 残りが [`MAX_CHUNK_SECONDS`] 以下なら末尾まで。超える場合は
/// `[MIN_CHUNK_SECONDS, MAX_CHUNK_SECONDS]` 全体から静かな無音区間を探し、
/// その中央で切る (話し言葉の途中を切りにくくする)。静かな区間が無ければ
/// 上限直前 [`SPLIT_SEARCH_SECONDS`] 秒の RMS 最小フレームで切り、
/// [`SPLIT_OVERLAP_SECONDS`] 秒重ねて認識結果を重複除去しながら結合する。
fn chunk_boundary(
    samples: &[f32],
    start: usize,
    max_samples: usize,
    sample_rate: usize,
) -> ChunkBoundary {
    let limit = (start + max_samples).min(samples.len());
    if limit >= samples.len() {
        return ChunkBoundary {
            end: samples.len(),
            next_start: samples.len(),
            overlap_speech: false,
        };
    }

    let min_chunk = (sample_rate as f32 * MIN_CHUNK_SECONDS) as usize;
    let frame = ((sample_rate as f32 * SPLIT_FRAME_SECONDS) as usize).max(1);
    let from = start + min_chunk;

    let mut rms_values = Vec::new();
    let mut pos = from;
    while pos + frame <= limit {
        let energy = samples[pos..pos + frame]
            .iter()
            .map(|sample| sample * sample)
            .sum::<f32>();
        rms_values.push((energy / frame as f32).sqrt());
        pos += frame;
    }
    if rms_values.is_empty() {
        return ChunkBoundary {
            end: limit,
            next_start: limit.saturating_sub(frame).max(start + 1),
            overlap_speech: false,
        };
    }
    let peak_rms = rms_values.iter().copied().fold(0.0f32, f32::max);
    let silence_threshold = (peak_rms * SILENCE_RELATIVE_RMS).max(SILENCE_MIN_RMS);

    // 最も長い静かな区間を優先する。同じ長さなら後ろ (上限に近い側) を選び、
    // なるべくチャンクを長く保つ。発話間の長い無音を短い語間の隙間より優先する。
    let mut silent_run: Option<(usize, usize)> = None;
    let mut run_start: Option<usize> = None;
    for (index, rms) in rms_values.iter().enumerate() {
        if *rms <= silence_threshold {
            run_start.get_or_insert(index);
        } else if let Some(begin) = run_start.take() {
            let length = index - begin;
            if length >= SILENCE_MIN_FRAMES && silent_run.is_none_or(|(_, best)| length >= best) {
                silent_run = Some((begin, length));
            }
        }
    }
    if let Some(begin) = run_start {
        let length = rms_values.len() - begin;
        if length >= SILENCE_MIN_FRAMES && silent_run.is_none_or(|(_, best)| length >= best) {
            silent_run = Some((begin, length));
        }
    }

    if let Some((begin, length)) = silent_run {
        let run_start_samples = from + begin * frame;
        let run_end_samples = (from + (begin + length) * frame).min(limit);
        // 次の発話の頭を欠かさないよう、終わり際から最大 1.5 秒だけ無音を
        // 次のチャンクへ残す。長大な無音を丸ごと持ち越さない。
        let lead_silence = (sample_rate as f32 * SPLIT_LEAD_SILENCE_SECONDS) as usize;
        let cut = run_end_samples
            .saturating_sub(lead_silence.min(run_end_samples - run_start_samples))
            .max(run_start_samples);
        return ChunkBoundary {
            end: cut,
            next_start: cut,
            overlap_speech: false,
        };
    }

    // 無音らしい区間が無い: 従来どおり上限直前の最も静かなフレームで切り、
    // 前後を重ねて語の取りこぼしを防ぐ。
    let search = (sample_rate as f32 * SPLIT_SEARCH_SECONDS) as usize;
    let fallback_from = start + max_samples.saturating_sub(search).max(min_chunk);
    let mut best_end = limit;
    let mut best_rms = f32::MAX;
    let mut pos = fallback_from;
    while pos + frame <= limit {
        let energy = samples[pos..pos + frame]
            .iter()
            .map(|sample| sample * sample)
            .sum::<f32>();
        let rms = (energy / frame as f32).sqrt();
        if rms < best_rms {
            best_rms = rms;
            best_end = pos + frame / 2;
        }
        pos += frame;
    }
    let end = best_end.max(start + min_chunk).min(limit);
    let overlap = (sample_rate as f32 * SPLIT_OVERLAP_SECONDS) as usize;
    let next_start = end.saturating_sub(overlap).max(start + 1);
    ChunkBoundary {
        end,
        next_start,
        overlap_speech: next_start < end,
    }
}

/// オーバーラップしたチャンクの末尾と先頭の重複文字を除去して結合する。
///
/// 完全一致する最長の接尾辞/接頭辞 (2 文字以上) を 1 個だけ残す。一致
/// しなければ通常のチャンク結合へフォールバックする。
fn merge_overlap_transcript(out: &mut String, part: &str) {
    let part = part.trim();
    if part.is_empty() {
        return;
    }
    if out.is_empty() {
        out.push_str(part);
        return;
    }
    let out_chars: Vec<char> = out.chars().collect();
    let part_chars: Vec<char> = part.chars().collect();
    let max_chars = OVERLAP_MERGE_MAX_CHARS
        .min(out_chars.len())
        .min(part_chars.len());
    for length in (2..=max_chars).rev() {
        let max_skip = OVERLAP_MERGE_MAX_SKIP_CHARS.min(out_chars.len() - length);
        for skip in 0..=max_skip {
            let end = out_chars.len() - skip;
            if out_chars[end - length..end] == part_chars[..length] {
                let mut merged: Vec<char> = out_chars[..end].to_vec();
                merged.extend_from_slice(&part_chars[length..]);
                *out = merged.into_iter().collect();
                return;
            }
        }
    }
    append_transcript(out, part);
}

/// チャンクの認識結果を連結する。
///
/// 英語の単語境界を壊さないよう空白を挟む。日本語同士の空白は後段の
/// `TextFormatter` が取り除く。
fn append_transcript(out: &mut String, part: &str) {
    let part = part.trim();
    if part.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(part);
}

// ---------------------------------------------------------------------------
// モデル解決
// ---------------------------------------------------------------------------
/// Parakeet (NeMo CTC) の model と tokens を探す。
///
/// 公式パッケージは `model.int8.onnx` と `tokens.txt` の 2 ファイル。
/// `--model-dir` に ONNX ファイル自体を渡した場合も受け付ける。
fn resolve_nemo_ctc_files(dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let base = if dir.is_file() {
        dir.parent().unwrap_or(Path::new(".")).to_path_buf()
    } else {
        dir.to_path_buf()
    };
    if !base.is_dir() {
        return Err(format!(
            "Parakeet モデルディレクトリが見つかりません: {}\n\
             次のいずれかで用意してください:\n{MODEL_DOWNLOAD_HINT}\
             または --model-dir /path/to/model-dir を指定してください。",
            base.display()
        ));
    }

    let model = if dir.is_file() && dir.extension().is_some_and(|ext| ext == "onnx") {
        Some(dir.to_path_buf())
    } else {
        ["model.int8.onnx", "model.onnx"]
            .iter()
            .map(|name| base.join(name))
            .find(|path| path.is_file())
    };
    let tokens = find_tokens_file(&base);

    let mut missing: Vec<&str> = Vec::with_capacity(2);
    if model.is_none() {
        missing.push("model (model.int8.onnx / model.onnx)");
    }
    if tokens.is_none() {
        missing.push("tokens (tokens.txt)");
    }
    if !missing.is_empty() {
        return Err(format!(
            "Parakeet モデルが見つかりません: {}\n\
             不足ファイル: {}\n\
             次のいずれかで用意してください:\n{MODEL_DOWNLOAD_HINT}\
             または --model-dir /path/to/model-dir を指定してください。",
            base.display(),
            missing.join(", ")
        ));
    }

    Ok((
        model.expect("model の存在を確認済み"),
        tokens.expect("tokens の存在を確認済み"),
    ))
}

/// `tokens.txt` を優先し、無ければ名前に `tokens` を含む `.txt` を探す。
fn find_tokens_file(dir: &Path) -> Option<PathBuf> {
    let preferred = dir.join("tokens.txt");
    if preferred.is_file() {
        return Some(preferred);
    }
    let mut candidates: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            name.ends_with(".txt") && name.contains("tokens")
        })
        .collect();
    candidates.sort();
    candidates.into_iter().next()
}

/// SenseVoice の `.onnx` と `tokens.txt` を探す。
fn resolve_sensevoice_files(dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let dir = dir.to_path_buf();
    let (base, model_candidates) = if dir.is_file() {
        let base = dir.parent().unwrap_or(Path::new(".")).to_path_buf();
        (base, vec![dir.clone()])
    } else {
        (
            dir.clone(),
            ["model.int8.onnx", "model.onnx", "model.fp16.onnx"]
                .iter()
                .map(|name| dir.join(name))
                .collect(),
        )
    };

    let Some(model) = model_candidates.iter().find(|path| path.is_file()) else {
        let names = model_candidates
            .iter()
            .map(|path| path.file_name().unwrap_or_default().to_string_lossy())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "SenseVoice モデルが見つかりません: {}\n\
             探したファイル: {names}\n\
             次のいずれかで用意してください:\n{MODEL_DOWNLOAD_HINT}\
             または --model-dir /path/to/model-dir を指定してください。",
            base.display()
        ));
    };
    let tokens = base.join("tokens.txt");
    if !tokens.is_file() {
        return Err(format!(
            "tokens.txt が見つかりません: {}\n\
             モデルの tar.bz2 を展開し直すか、--model-dir を確認してください。",
            tokens.display()
        ));
    }
    Ok((model.clone(), tokens))
}

/// ReazonSpeech Zipformer の encoder/decoder/joiner/tokens を探す。
fn resolve_reazonspeech_files(dir: &Path) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), String> {
    let base = if dir.is_file() {
        dir.parent().unwrap_or(Path::new(".")).to_path_buf()
    } else {
        dir.to_path_buf()
    };
    let encoder = base.join("encoder-epoch-99-avg-1.int8.onnx");
    let decoder = base.join("decoder-epoch-99-avg-1.onnx");
    let joiner = base.join("joiner-epoch-99-avg-1.int8.onnx");
    let tokens = base.join("tokens.txt");
    let expected = [
        ("encoder", &encoder),
        ("decoder", &decoder),
        ("joiner", &joiner),
        ("tokens", &tokens),
    ];
    let missing: Vec<String> = expected
        .iter()
        .filter(|(_, path)| !path.is_file())
        .map(|(name, path)| {
            format!(
                "{name}: {}",
                path.file_name().unwrap_or_default().to_string_lossy()
            )
        })
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "ReazonSpeech モデルが見つかりません: {}\n\
             不足ファイル: {}\n\
             次のいずれかで用意してください:\n{MODEL_DOWNLOAD_HINT}\
             または --model-dir /path/to/model-dir を指定してください。",
            base.display(),
            missing.join(", ")
        ));
    }
    Ok((encoder, decoder, joiner, tokens))
}

/// Haas-ja (NeMo transducer) の encoder/decoder/joiner/tokens を探す。
///
/// 量子化版の `encoder.quantized.onnx` を優先し、旧 fp32 版の
/// `encoder.onnx` もフォールバックとして受け付ける。どちらも外部データ
/// `encoder.data` を参照するため、同じディレクトリに存在することも確認する。
fn resolve_haas_files(dir: &Path) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), String> {
    let base = if dir.is_file() {
        dir.parent().unwrap_or(Path::new(".")).to_path_buf()
    } else {
        dir.to_path_buf()
    };
    let encoder = ["encoder.quantized.onnx", "encoder.onnx"]
        .iter()
        .map(|name| base.join(name))
        .find(|path| path.is_file());
    let encoder_data = base.join("encoder.data");
    let decoder = base.join("decoder.onnx");
    let joiner = base.join("joiner.onnx");
    let tokens = base.join("tokens.txt");

    let mut missing = Vec::new();
    if encoder.is_none() {
        missing.push("encoder.quantized.onnx (または encoder.onnx)".to_string());
    }
    for (name, path) in [
        ("encoder.data", &encoder_data),
        ("decoder", &decoder),
        ("joiner", &joiner),
        ("tokens", &tokens),
    ] {
        if !path.is_file() {
            missing.push(format!(
                "{name}: {}",
                path.file_name().unwrap_or_default().to_string_lossy()
            ));
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "Haas-ja モデルが見つかりません: {}\n\
             不足ファイル: {}\n\
             次のいずれかで用意してください:\n{MODEL_DOWNLOAD_HINT}\
             または --model-dir /path/to/model-dir を指定してください。",
            base.display(),
            missing.join(", ")
        ));
    }
    Ok((
        encoder.expect("encoder の存在を確認済み"),
        decoder,
        joiner,
        tokens,
    ))
}

/// Kanaria v1.0 (RNN-T) の encoder/decoder/joiner/tokens を探す。
///
/// 配布ファイルは `encoder.q8.onnx` / `decoder.onnx` / `joiner.onnx` /
/// `tokens.txt` の 4 つ。
fn resolve_kanaria_files(dir: &Path) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), String> {
    let base = if dir.is_file() {
        dir.parent().unwrap_or(Path::new(".")).to_path_buf()
    } else {
        dir.to_path_buf()
    };
    let encoder = base.join("encoder.q8.onnx");
    let decoder = base.join("decoder.onnx");
    let joiner = base.join("joiner.onnx");
    let tokens = base.join("tokens.txt");
    let expected = [
        ("encoder", &encoder),
        ("decoder", &decoder),
        ("joiner", &joiner),
        ("tokens", &tokens),
    ];
    let missing: Vec<String> = expected
        .iter()
        .filter(|(_, path)| !path.is_file())
        .map(|(name, path)| {
            format!(
                "{name}: {}",
                path.file_name().unwrap_or_default().to_string_lossy()
            )
        })
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "Kanaria v1.0 モデルが見つかりません: {}\n\
             不足ファイル: {}\n\
             次のいずれかで用意してください:\n{MODEL_DOWNLOAD_HINT}\
             または --model-dir /path/to/model-dir を指定してください。",
            base.display(),
            missing.join(", ")
        ));
    }
    Ok((encoder, decoder, joiner, tokens))
}

/// モデル未配置時の案内。外部 URL は示さず、配布元の設定を促す。
const MODEL_DOWNLOAD_HINT: &str = "\
  設定画面の「モデル」タブからダウンロードしてください。\n\
  配布元はデータフォルダの config.toml の model_base_url で指定します。\n";

fn path_string(path: &Path) -> Result<CString, String> {
    CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| format!("パスに NUL 文字が含まれています: {}", path.display()))
}

fn text_string(value: &str) -> Result<CString, String> {
    CString::new(value).map_err(|_| format!("文字列に NUL 文字が含まれています: {value:?}"))
}

/// C 構造体をゼロ初期化し、全モデルで共通の値だけ埋める。
///
/// ゼロ初期化により未使用モデルのポインタはすべて NULL になり、
/// sherpa-onnx 側で「未設定」として扱われる。
fn empty_config(config: &Config) -> SherpaOnnxOfflineRecognizerConfig {
    // SAFETY: この C 構造体は NULL ポインタと 0 を有効な未設定値として扱う。
    let mut cfg: SherpaOnnxOfflineRecognizerConfig = unsafe { std::mem::zeroed() };
    cfg.feat_config.sample_rate = config.sample_rate as i32;
    cfg.feat_config.feature_dim = config::FEATURE_DIM;
    cfg.model_config.num_threads = config
        .num_threads
        .clamp(config::MIN_NUM_THREADS, config::MAX_NUM_THREADS);
    cfg.model_config.debug = 0;
    cfg.max_active_paths = config::MAX_ACTIVE_PATHS;
    cfg
}

/// SenseVoice 用の C 設定を組み立てて認識器を作る。
///
/// 設定内の `CString` は呼び出し中だけ生かせばよい。C API は初期化時に
/// 文字列を内部へコピーする。
fn create_sense_voice(config: &Config, model: &Path, tokens: &Path) -> Result<Recognizer, String> {
    let model = path_string(model)?;
    let tokens = path_string(tokens)?;
    let provider = text_string(&config.provider)?;
    let language = text_string(&config.language)?;

    let mut cfg = empty_config(config);
    cfg.model_config.tokens = tokens.as_ptr();
    cfg.model_config.provider = provider.as_ptr();
    cfg.model_config.sense_voice = SherpaOnnxOfflineSenseVoiceModelConfig {
        model: model.as_ptr(),
        language: language.as_ptr(),
        use_itn: i32::from(config.use_itn),
    };
    let decoding = text_string("greedy_search")?;
    cfg.decoding_method = decoding.as_ptr();

    // SAFETY: cfg のポインタはすべて生存中の CString を指している。
    let recognizer =
        unsafe { (crate::dll::api()?.create_offline_recognizer)(std::ptr::from_ref(&cfg).cast()) };
    Recognizer::from_raw(recognizer.cast())
}

/// Transducer 用の C 設定を組み立てて認識器を作る。
///
/// ReazonSpeech は encoder のメタデータから自動判定させて 80 次元、
/// Haas-ja は NeMo transducer として 128 次元を要求する。Kanaria は
/// encoder に `model_type` メタデータが無いため `transducer` を明示する。
fn create_transducer(
    config: &Config,
    encoder: &Path,
    decoder: &Path,
    joiner: &Path,
    tokens: &Path,
    model_type: Option<&str>,
    feature_dim: i32,
) -> Result<Recognizer, String> {
    let encoder = path_string(encoder)?;
    let decoder = path_string(decoder)?;
    let joiner = path_string(joiner)?;
    let tokens = path_string(tokens)?;
    let provider = text_string(&config.provider)?;
    let model_type = model_type.map(text_string).transpose()?;
    let decoding = text_string("greedy_search")?;

    let mut cfg = empty_config(config);
    cfg.feat_config.feature_dim = feature_dim;
    cfg.model_config.transducer = SherpaOnnxOfflineTransducerModelConfig {
        encoder: encoder.as_ptr(),
        decoder: decoder.as_ptr(),
        joiner: joiner.as_ptr(),
    };
    cfg.model_config.tokens = tokens.as_ptr();
    cfg.model_config.provider = provider.as_ptr();
    if let Some(model_type) = &model_type {
        cfg.model_config.model_type = model_type.as_ptr();
    }
    cfg.decoding_method = decoding.as_ptr();

    // SAFETY: cfg のポインタはすべて生存中の CString を指している。
    let recognizer =
        unsafe { (crate::dll::api()?.create_offline_recognizer)(std::ptr::from_ref(&cfg).cast()) };
    Recognizer::from_raw(recognizer.cast())
}

/// NeMo CTC (Parakeet) 用の C 設定を組み立てて認識器を作る。
fn create_nemo_ctc(config: &Config, model: &Path, tokens: &Path) -> Result<Recognizer, String> {
    let model = path_string(model)?;
    let tokens = path_string(tokens)?;
    let provider = text_string(&config.provider)?;
    let decoding = text_string("greedy_search")?;

    let mut cfg = empty_config(config);
    cfg.model_config.nemo_ctc = SherpaOnnxOfflineNemoEncDecCtcModelConfig {
        model: model.as_ptr(),
    };
    cfg.model_config.tokens = tokens.as_ptr();
    cfg.model_config.provider = provider.as_ptr();
    cfg.decoding_method = decoding.as_ptr();

    // SAFETY: cfg のポインタはすべて生存中の CString を指している。
    let recognizer =
        unsafe { (crate::dll::api()?.create_offline_recognizer)(std::ptr::from_ref(&cfg).cast()) };
    Recognizer::from_raw(recognizer.cast())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn struct_sizes_match_c_api_header() {
        use std::mem::{offset_of, size_of};
        // c-api.h を MSVC でコンパイルして得た実測値。
        assert_eq!(size_of::<SherpaOnnxOfflineRecognizerConfig>(), 608);
        assert_eq!(size_of::<SherpaOnnxOfflineModelConfig>(), 504);
        assert_eq!(size_of::<SherpaOnnxOfflineSenseVoiceModelConfig>(), 24);
        assert_eq!(size_of::<SherpaOnnxOfflineWhisperModelConfig>(), 48);
        assert_eq!(size_of::<SherpaOnnxFeatureConfig>(), 8);
        assert_eq!(size_of::<SherpaOnnxHomophoneReplacerConfig>(), 24);
        assert_eq!(
            offset_of!(SherpaOnnxOfflineRecognizerConfig, model_config),
            8
        );
        assert_eq!(
            offset_of!(SherpaOnnxOfflineRecognizerConfig, lm_config),
            512
        );
        assert_eq!(offset_of!(SherpaOnnxOfflineModelConfig, whisper), 40);
        assert_eq!(offset_of!(SherpaOnnxOfflineModelConfig, sense_voice), 152);
        assert_eq!(offset_of!(SherpaOnnxOfflineModelConfig, qwen3_asr), 408);
    }

    #[test]
    fn long_audio_splits_at_silent_run_anywhere_in_window() {
        let rate = 16_000;
        let max = rate * 15;
        // 10.0〜10.3 秒の静かな区間を [5, 15] 秒の探索範囲で見つける。
        let mut samples = vec![0.1f32; rate * 40];
        let gap_start = rate * 10;
        let gap_len = rate * 3 / 10;
        samples[gap_start..gap_start + gap_len].fill(0.0);

        let boundary = chunk_boundary(&samples, 0, max, rate);
        assert!(
            (gap_start..=gap_start + gap_len).contains(&boundary.end),
            "boundary={boundary:?}"
        );
        assert!(!boundary.overlap_speech, "無音で切れたら重複不要");
        assert_eq!(boundary.next_start, boundary.end);
        assert!(boundary.end <= max);

        // 同じ長さの静かな区間が複数あるときは、上限に近い後ろ側を優先する。
        let mut multiple = samples.clone();
        let later = rate * 13;
        multiple[later..later + gap_len].fill(0.0);
        let boundary = chunk_boundary(&multiple, 0, max, rate);
        assert!((later..=later + gap_len).contains(&boundary.end));

        // より長い静かな区間があれば、そちらを優先する。
        let mut longest = samples.clone();
        let early = rate * 8;
        let early_len = rate / 2;
        longest[early..early + early_len].fill(0.0);
        let boundary = chunk_boundary(&longest, 0, max, rate);
        assert!((early..=early + early_len).contains(&boundary.end));

        let next = chunk_boundary(&samples, boundary.end, max, rate);
        assert!(next.end > boundary.end);
        assert!(next.end - boundary.end <= max);
        assert!(next.end <= samples.len());
    }

    #[test]
    fn long_audio_without_silence_overlaps_and_merges() {
        let rate = 16_000;
        let max = rate * 15;
        // 全フレームが同じ音量で無音区間が無い 40 秒の音声。
        let samples = vec![0.1f32; rate * 40];
        let boundary = chunk_boundary(&samples, 0, max, rate);
        assert!(boundary.end <= max);
        assert!(boundary.next_start < boundary.end, "重複区間が無い");
        assert!(boundary.overlap_speech);
        assert!(boundary.end - boundary.next_start >= rate - 10);
    }

    #[test]
    fn overlap_transcript_deduplicates_prefix() {
        let mut text = String::from("今日は会議");
        merge_overlap_transcript(&mut text, "会議です");
        assert_eq!(text, "今日は会議です");

        // 前のチャンクが語の途中形を余分に吐いていても、重なりを拾って捨てる。
        let mut text = String::from("今日は会議だ");
        merge_overlap_transcript(&mut text, "会議です");
        assert_eq!(text, "今日は会議です");

        let mut text = String::from("今日は");
        merge_overlap_transcript(&mut text, "会議です");
        assert_eq!(text, "今日は 会議です");
    }

    #[test]
    fn transcript_chunks_join_with_a_space() {
        let mut text = String::new();
        append_transcript(&mut text, " こんにちは ");
        append_transcript(&mut text, "");
        append_transcript(&mut text, "world");
        assert_eq!(text, "こんにちは world");
    }

    #[test]
    #[ignore = "実モデルと sherpa-onnx DLL が必要"]
    fn transcribes_reference_wav() {
        let config = Config::default();
        let engine = Engine::build(&config).expect("エンジン初期化");
        let wav = std::fs::read(config.sensevoice_model_dir.join("test_wavs/ja.wav"))
            .expect("ja.wav を読めません");
        let samples = parse_wav(&wav);
        assert_eq!(samples.len(), 115200);
        let text = engine.transcribe(&samples);
        eprintln!(
            "hotwords_supported={} text={text:?}",
            engine.supports_hotwords()
        );
        assert_eq!(
            text,
            "うちの中学は弁当制で持っていきない場合は50円の学校販売のパンを買う。"
        );
    }

    #[test]
    #[ignore = "実モデルと sherpa-onnx DLL が必要"]
    fn transcribes_reazonspeech_wav() {
        let config = Config {
            model: "reazonspeech".to_string(),
            ..Config::default()
        };
        let engine = Engine::build(&config).expect("エンジン初期化");
        let wav = std::fs::read(config.sensevoice_model_dir.join("test_wavs/ja.wav"))
            .expect("ja.wav を読めません");
        let samples = parse_wav(&wav);
        let text = engine.transcribe(&samples);
        eprintln!("text={text:?}");
        assert_eq!(
            text,
            "うちの中学は弁当制で持っていけない場合は五十円の学校販売のパンを買う"
        );
    }

    #[test]
    #[ignore = "実モデルと sherpa-onnx DLL が必要"]
    fn transcribes_haas_wav() {
        let config = Config {
            model: "haas-ja-v1.0".to_string(),
            ..Config::default()
        };
        let engine = Engine::build(&config).expect("エンジン初期化");
        let wav = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("models/sherpa-onnx-zipformer-ja-reazonspeech-2024-08-01/test_wavs/1.wav"),
        )
        .expect("1.wav を読めません");
        let samples = parse_wav(&wav);
        let text = engine.transcribe(&samples);
        eprintln!("text={text:?}");
        assert!(!text.trim().is_empty());
    }

    #[test]
    fn resolves_parakeet_files_prefers_int8() {
        let dir = std::env::temp_dir().join(format!(
            "BAREVoiceJP-parakeet-resolve-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("一時ディレクトリ作成");
        fs::write(dir.join("model.onnx"), b"").expect("fp32 モデル");
        fs::write(dir.join("model.int8.onnx"), b"").expect("int8 モデル");
        fs::write(dir.join("tokens.txt"), b"").expect("tokens");

        let (model, tokens) = resolve_nemo_ctc_files(&dir).expect("Parakeet ファイル解決");
        assert!(model.ends_with("model.int8.onnx"));
        assert!(tokens.ends_with("tokens.txt"));

        fs::remove_file(dir.join("model.int8.onnx")).expect("int8 を削除");
        let (model, _) = resolve_nemo_ctc_files(&dir).expect("fp32 へフォールバック");
        assert!(model.ends_with("model.onnx"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_kanaria_files_requires_all_four_files() {
        let dir = std::env::temp_dir().join(format!(
            "BAREVoiceJP-kanaria-resolve-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("一時ディレクトリ作成");
        for name in ["encoder.q8.onnx", "decoder.onnx", "joiner.onnx"] {
            fs::write(dir.join(name), b"").expect("ダミーファイル作成");
        }
        let error = resolve_kanaria_files(&dir).expect_err("tokens.txt 不足");
        assert!(error.contains("tokens.txt"), "{error}");

        fs::write(dir.join("tokens.txt"), b"").expect("tokens 作成");
        let (encoder, decoder, joiner, tokens) =
            resolve_kanaria_files(&dir).expect("Kanaria ファイル解決");
        assert!(encoder.ends_with("encoder.q8.onnx"));
        assert!(decoder.ends_with("decoder.onnx"));
        assert!(joiner.ends_with("joiner.onnx"));
        assert!(tokens.ends_with("tokens.txt"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "実モデルと sherpa-onnx DLL が必要"]
    fn transcribes_kanaria_v1_wav() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let model_dir = root.join("models/Kanaria-v1.0-onnx");
        let config = Config {
            model: "kanaria-v1.0".to_string(),
            kanaria_model_dir: model_dir,
            ..Config::default()
        };
        let engine = Engine::build(&config).expect("エンジン初期化");
        let wav = std::fs::read(
            root.join("models/sherpa-onnx-zipformer-ja-reazonspeech-2024-08-01/test_wavs/1.wav"),
        )
        .expect("1.wav を読めません");
        let samples = parse_wav(&wav);
        let text = engine.transcribe(&samples);
        eprintln!("text={text:?}");
        assert!(text.contains("気象庁"), "text={text:?}");
    }

    #[test]
    #[ignore = "実モデルと sherpa-onnx DLL が必要"]
    fn transcribes_parakeet_ja_wav() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let model_dir = root.join("models/sherpa-onnx-nemo-parakeet-tdt_ctc-0.6b-ja-35000-int8");
        let config = Config {
            model: "parakeet-ja".to_string(),
            parakeet_model_dir: model_dir.clone(),
            ..Config::default()
        };
        let engine = Engine::build(&config).expect("エンジン初期化");
        let wav = std::fs::read(
            root.join("models/sherpa-onnx-zipformer-ja-reazonspeech-2024-08-01/test_wavs/1.wav"),
        )
        .expect("1.wav を読めません");
        let samples = parse_wav(&wav);
        let text = engine.transcribe(&samples);
        eprintln!("text={text:?}");
        assert!(text.contains("気象庁"), "text={text:?}");
    }

    #[test]
    fn resolves_haas_files_prefers_quantized_encoder() {
        let dir =
            std::env::temp_dir().join(format!("BAREVoiceJP-haas-resolve-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("一時ディレクトリ作成");
        for name in [
            "encoder.quantized.onnx",
            "decoder.onnx",
            "joiner.onnx",
            "tokens.txt",
        ] {
            fs::write(dir.join(name), b"").expect("ダミーファイル作成");
        }

        let error = resolve_haas_files(&dir).expect_err("encoder.data 不足");
        assert!(error.contains("encoder.data"), "{error}");

        fs::write(dir.join("encoder.data"), b"").expect("外部データ作成");
        let (encoder, decoder, joiner, tokens) =
            resolve_haas_files(&dir).expect("Haas ファイル解決");
        assert!(encoder.ends_with("encoder.quantized.onnx"));
        assert!(decoder.ends_with("decoder.onnx"));
        assert!(joiner.ends_with("joiner.onnx"));
        assert!(tokens.ends_with("tokens.txt"));

        // 旧 fp32 版の encoder.onnx だけでもフォールバックで解決できる。
        fs::remove_file(dir.join("encoder.quantized.onnx")).expect("量子化版を削除");
        fs::write(dir.join("encoder.onnx"), b"").expect("旧 encoder 作成");
        let (encoder, _, _, _) = resolve_haas_files(&dir).expect("旧 Haas ファイル解決");
        assert!(encoder.ends_with("encoder.onnx"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "実モデルと sherpa-onnx DLL が必要"]
    fn long_audio_keeps_words_across_chunks() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let dir = root.join("models/sherpa-onnx-zipformer-ja-reazonspeech-2024-08-01");
        if !dir.is_dir() {
            eprintln!("ReazonSpeech モデルが無いためスキップ: {}", dir.display());
            return;
        }
        let config = Config {
            model: "reazonspeech".to_string(),
            model_dir_override: Some(dir.clone()),
            num_threads: 4,
            ..Config::default()
        };
        let engine = Engine::build(&config).expect("engine");
        let load = |name: &str| -> Vec<f32> {
            parse_wav(&fs::read(dir.join("test_wavs").join(name)).expect("wav"))
        };
        let w1 = load("1.wav");
        let w2 = load("2.wav");
        let w4 = load("4.wav");
        let w5 = load("5.wav");
        let mut with_gap = w1.clone();
        with_gap.extend(std::iter::repeat_n(0.0f32, 16_000 * 4));
        with_gap.extend_from_slice(&w2);

        let cases: Vec<(&str, Vec<f32>, Vec<&str>)> = vec![
            (
                "1+2",
                [&w1[..], &w2[..]].concat(),
                vec!["気象庁", "交通への影響", "落雪", "呼びかけ", "おじいさん"],
            ),
            (
                "2+1",
                [&w2[..], &w1[..]].concat(),
                vec!["気象庁", "交通への影響", "落雪", "呼びかけ", "おじいさん"],
            ),
            (
                "1+4s+2",
                with_gap,
                vec!["気象庁", "交通への影響", "落雪", "呼びかけ", "おじいさん"],
            ),
            (
                "4+5",
                [&w4[..], &w5[..]].concat(),
                vec!["打ち上げ", "百億円", "風で舞い", "看板", "持ち主"],
            ),
        ];
        for (name, samples, required) in cases {
            let text = engine.transcribe(&samples);
            eprintln!("CASE {name}: {text}");
            for phrase in required {
                assert!(text.contains(phrase), "{name}: {phrase:?} が欠落: {text:?}");
            }
            if name != "4+5" {
                assert!(
                    text.contains("はやく") || text.contains("早く"),
                    "{name}: 語頭が欠落: {text:?}"
                );
            }
        }
    }

    fn parse_wav(bytes: &[u8]) -> Vec<f32> {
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
