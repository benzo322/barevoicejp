//! silero VAD の C API バインディング。
//!
//! ライブプレビュー用に、発話区間の開始・終了を検出する。モデル本体は
//! exe に埋め込み、初回利用時にデータフォルダへ書き出して C API へ
//! パスを渡す (C API はモデルのバイト列を直接受け取れない)。
//!
//! このモジュールはプレビューからのみ使う。VAD の初期化に失敗しても
//! 通常の Push-to-Talk 推論・貼り付けには影響させない。

use std::ffi::{CString, c_char, c_void};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::config::Config;

/// exe に埋め込む silero VAD モデル。
///
/// sherpa-onnx 公式配布の `silero_vad.onnx` (643,854 バイト)。
const EMBEDDED_MODEL: &[u8] = include_bytes!("../assets/silero_vad.onnx");
/// データフォルダへ書き出すときのファイル名。
const MODEL_FILE: &str = "silero_vad.onnx";

/// 発話とみなす確率のしきい値。
const VAD_THRESHOLD: f32 = 0.5;
/// これだけ無音が続いたら区間を確定する (秒)。
pub(crate) const MIN_SILENCE_SECONDS: f32 = 0.35;
/// これ未満の音声は区間として採用しない (秒)。
const VAD_MIN_SPEECH_SECONDS: f32 = 0.25;
/// 区間の最大長 (秒)。超えると sherpa 側がしきい値を上げて区切りを促す。
const VAD_MAX_SPEECH_SECONDS: f32 = 10.0;
/// VAD の入力ウィンドウ (サンプル数)。
const VAD_WINDOW_SIZE: i32 = 512;
/// VAD 内部バッファ (秒)。区間は都度取り出すため 30 秒で十分。
const VAD_BUFFER_SECONDS: f32 = 30.0;
/// VAD 用スレッド数。ASR に CPU を残すため 1 固定。
const VAD_NUM_THREADS: i32 = 1;

// ---------------------------------------------------------------------------
// C-API 構造体 (フィールド順は c-api.h と完全に一致させる)
// ---------------------------------------------------------------------------
#[repr(C)]
struct SherpaOnnxSileroVadModelConfig {
    model: *const c_char,
    threshold: f32,
    min_silence_duration: f32,
    min_speech_duration: f32,
    window_size: i32,
    max_speech_duration: f32,
}

#[repr(C)]
struct SherpaOnnxTenVadModelConfig {
    model: *const c_char,
    threshold: f32,
    min_silence_duration: f32,
    min_speech_duration: f32,
    window_size: i32,
    max_speech_duration: f32,
}

#[repr(C)]
struct SherpaOnnxVadModelConfig {
    silero_vad: SherpaOnnxSileroVadModelConfig,
    sample_rate: i32,
    num_threads: i32,
    provider: *const c_char,
    debug: i32,
    ten_vad: SherpaOnnxTenVadModelConfig,
}

#[repr(C)]
struct SherpaOnnxSpeechSegment {
    start: i32,
    samples: *mut f32,
    n: i32,
}

// ---------------------------------------------------------------------------
// モデルファイル
// ---------------------------------------------------------------------------
static MODEL_PATH: LazyLock<Result<PathBuf, String>> = LazyLock::new(write_embedded_model);

/// 埋め込みモデルをデータフォルダへ書き出し、そのパスを返す。
///
/// 既に同じサイズのファイルがあれば再利用する。書き込みは一時ファイルへ
/// 行ってから置き換え、途中で失敗しても不完全なファイルを残さない。
fn write_embedded_model() -> Result<PathBuf, String> {
    let dir = crate::config::models_root();
    fs::create_dir_all(&dir).map_err(|exc| {
        format!(
            "VAD モデルのフォルダを作成できません ({}): {exc}",
            dir.display()
        )
    })?;
    let path = dir.join(MODEL_FILE);
    let expected = EMBEDDED_MODEL.len() as u64;
    if fs::metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() == expected) {
        return Ok(path);
    }

    let temp = dir.join(format!("{MODEL_FILE}.tmp"));
    if let Err(exc) = fs::write(&temp, EMBEDDED_MODEL) {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "VAD モデルを書き出せません ({}): {exc}",
            temp.display()
        ));
    }
    if path.exists()
        && let Err(exc) = fs::remove_file(&path)
    {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "古い VAD モデルを置き換えられません ({}): {exc}",
            path.display()
        ));
    }
    if let Err(exc) = fs::rename(&temp, &path) {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "VAD モデルを配置できません ({}): {exc}",
            path.display()
        ));
    }
    crate::info!("VAD モデルを配置しました: {}", path.display());
    Ok(path)
}

/// 埋め込みモデルの配置先パス。初回だけ書き出す。
pub(crate) fn model_path() -> Result<&'static Path, String> {
    match &*MODEL_PATH {
        Ok(path) => Ok(path),
        Err(exc) => Err(exc.clone()),
    }
}

// ---------------------------------------------------------------------------
// ハンドル
// ---------------------------------------------------------------------------
/// VAD ハンドル。ドロップ時に必ず C API で破棄する。
pub(crate) struct Vad(*const c_void);

impl Vad {
    /// silero VAD を初期化する。
    pub(crate) fn create(config: &Config) -> Result<Self, String> {
        let path = model_path()?;
        Self::create_with_model(config, path)
    }

    /// モデルパスを明示して VAD を初期化する (テスト・検証用)。
    pub(crate) fn create_with_model(config: &Config, path: &Path) -> Result<Self, String> {
        let api = crate::dll::vad_api()?;
        let model = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| format!("VAD モデルのパスに NUL 文字があります: {}", path.display()))?;
        let provider = CString::new(config.provider.as_str())
            .map_err(|_| format!("provider に NUL 文字があります: {:?}", config.provider))?;

        // SAFETY: この C 構造体はゼロ初期化を「未設定」として扱う。
        let mut cfg: SherpaOnnxVadModelConfig = unsafe { std::mem::zeroed() };
        cfg.silero_vad = SherpaOnnxSileroVadModelConfig {
            model: model.as_ptr(),
            threshold: VAD_THRESHOLD,
            min_silence_duration: MIN_SILENCE_SECONDS,
            min_speech_duration: VAD_MIN_SPEECH_SECONDS,
            window_size: VAD_WINDOW_SIZE,
            max_speech_duration: VAD_MAX_SPEECH_SECONDS,
        };
        cfg.sample_rate = config.sample_rate as i32;
        cfg.num_threads = VAD_NUM_THREADS;
        cfg.provider = provider.as_ptr();

        // SAFETY: cfg のポインタはすべて生存中の CString を指している。
        let ptr = unsafe { (api.create)(std::ptr::from_ref(&cfg).cast(), VAD_BUFFER_SECONDS) };
        if ptr.is_null() {
            return Err(format!(
                "silero VAD を初期化できません (model={}, provider={})",
                path.display(),
                config.provider
            ));
        }
        crate::debug!(
            "VAD 準備完了 (min_silence={}s, max_speech={}s)",
            MIN_SILENCE_SECONDS,
            VAD_MAX_SPEECH_SECONDS
        );
        Ok(Self(ptr))
    }

    /// 16kHz / mono / f32 のサンプルを VAD へ追加する。
    pub(crate) fn accept(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let Ok(api) = crate::dll::vad_api() else {
            return;
        };
        let count = i32::try_from(samples.len()).unwrap_or(i32::MAX);
        // SAFETY: self.0 は有効な VAD、samples は呼び出し中有効。
        unsafe {
            (api.accept_waveform)(self.0, samples.as_ptr(), count);
        }
    }

    /// 現在発話中と判定されているか。
    pub(crate) fn detected(&self) -> bool {
        let Ok(api) = crate::dll::vad_api() else {
            return false;
        };
        // SAFETY: self.0 は有効な VAD。
        unsafe { (api.detected)(self.0) != 0 }
    }

    /// 確定済みの区間が残っていないか。
    pub(crate) fn empty(&self) -> bool {
        crate::dll::vad_api()
            .map(|api| {
                // SAFETY: self.0 は有効な VAD。
                unsafe { (api.empty)(self.0) != 0 }
            })
            .unwrap_or(true)
    }

    /// 確定済みの区間を 1 つ取り出す。無ければ `None`。
    ///
    /// C API の `Front` は呼び出し側が所有するコピーを返すため、ポインタを
    /// 保持したまま `Pop` してよい。
    pub(crate) fn next_segment(&self) -> Option<SpeechSegment> {
        let api = crate::dll::vad_api().ok()?;
        // SAFETY: self.0 は有効な VAD。
        if unsafe { (api.empty)(self.0) } != 0 {
            return None;
        }
        let segment = unsafe { (api.front)(self.0) };
        if segment.is_null() {
            return None;
        }
        // SAFETY: Front が非 NULL を返したので Pop してよい。
        unsafe {
            (api.pop)(self.0);
        }
        Some(SpeechSegment(segment))
    }

    /// 発話中でも区間を強制的に確定する。
    ///
    /// 無音が来ないまま区間が長くなったときの安全弁。確定後も同じ VAD で
    /// 次の区間を受け付けられる。
    pub(crate) fn flush(&self) {
        if let Ok(api) = crate::dll::vad_api() {
            // SAFETY: self.0 は有効な VAD。
            unsafe {
                (api.flush)(self.0);
            }
        }
    }

    /// 次の発話ストリームを受け付けられるよう内部状態をリセットする。
    pub(crate) fn reset(&self) {
        if let Ok(api) = crate::dll::vad_api() {
            // SAFETY: self.0 は有効な VAD。
            unsafe {
                (api.reset)(self.0);
            }
        }
    }
}

impl Drop for Vad {
    fn drop(&mut self) {
        // SAFETY: `create` が非 NULL を確認した所有ハンドルだけを保持する。
        if let Ok(api) = crate::dll::vad_api() {
            unsafe {
                (api.destroy)(self.0);
            }
        }
    }
}

// SAFETY: VAD はワーカースレッドだけが使用する。C API のハンドルを
// 複数スレッドから同時に操作しない前提でスレッド間の移動を許可する。
unsafe impl Send for Vad {}

/// VAD が返した確定済み区間。ドロップ時に C API で破棄する。
pub(crate) struct SpeechSegment(*const c_void);

impl SpeechSegment {
    /// VAD の入力開始からの区間先頭サンプル位置。
    pub(crate) fn start(&self) -> u64 {
        // SAFETY: self.0 は C API が返した有効な SpeechSegment。
        let segment = unsafe { &*(self.0 as *const SherpaOnnxSpeechSegment) };
        segment.start.max(0) as u64
    }

    /// 区間のサンプル列。
    pub(crate) fn samples(&self) -> &[f32] {
        // SAFETY: self.0 は C API が返した有効な SpeechSegment で、
        // samples は n 個の有効な f32 を指す。
        let segment = unsafe { &*(self.0 as *const SherpaOnnxSpeechSegment) };
        if segment.samples.is_null() || segment.n <= 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(segment.samples, segment.n as usize) }
        }
    }
}

impl Drop for SpeechSegment {
    fn drop(&mut self) {
        // SAFETY: `Front` が非 NULL を返した区間だけを保持する。
        if let Ok(api) = crate::dll::vad_api() {
            unsafe {
                (api.destroy_segment)(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes_match_c_api_header() {
        use std::mem::{offset_of, size_of};
        // c-api.h を 64-bit でコンパイルして得た実測値。
        assert_eq!(size_of::<SherpaOnnxSileroVadModelConfig>(), 32);
        assert_eq!(size_of::<SherpaOnnxTenVadModelConfig>(), 32);
        assert_eq!(size_of::<SherpaOnnxVadModelConfig>(), 88);
        assert_eq!(size_of::<SherpaOnnxSpeechSegment>(), 24);
        assert_eq!(offset_of!(SherpaOnnxVadModelConfig, sample_rate), 32);
        assert_eq!(offset_of!(SherpaOnnxVadModelConfig, provider), 40);
        assert_eq!(offset_of!(SherpaOnnxVadModelConfig, ten_vad), 56);
        assert_eq!(offset_of!(SherpaOnnxSpeechSegment, samples), 8);
        assert_eq!(offset_of!(SherpaOnnxSpeechSegment, n), 16);
    }

    /// ReazonSpeech の実 WAV を VAD に通し、区間ごとに推論できること。
    ///
    /// `target/<profile>/deps/` に同梱 DLL を置き、`--ignored` で実行する。
    #[test]
    #[ignore = "実モデルと sherpa-onnx DLL が必要"]
    fn detects_and_decodes_speech_segments() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let model_dir = root.join("models/sherpa-onnx-zipformer-ja-reazonspeech-2024-08-01");
        let config = Config {
            model: "reazonspeech".to_string(),
            reazonspeech_model_dir: model_dir.clone(),
            ..Config::default()
        };
        let engine = crate::engine::Engine::build(&config).expect("ReazonSpeech を初期化");
        let vad = Vad::create_with_model(&config, &root.join("assets/silero_vad.onnx"))
            .expect("VAD を初期化");

        let samples = read_wav(&model_dir.join("test_wavs/1.wav"));
        let mut segments = 0;
        let mut decode_segment = |segment: &SpeechSegment| {
            let text = engine.transcribe(segment.samples());
            assert!(!text.trim().is_empty(), "区間の認識結果が空");
            segments += 1;
        };

        for chunk in samples.chunks(1_600) {
            vad.accept(chunk);
            while let Some(segment) = vad.next_segment() {
                decode_segment(&segment);
            }
        }
        vad.flush();
        while let Some(segment) = vad.next_segment() {
            decode_segment(&segment);
        }

        assert!(segments >= 2, "区間が分割されていない: {segments}");
    }

    /// 16-bit PCM の WAV を f32 へ変換する。
    fn read_wav(path: &Path) -> Vec<f32> {
        let bytes = fs::read(path).unwrap_or_else(|exc| panic!("{}: {exc}", path.display()));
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
        panic!("data チャンクが見つかりません: {}", path.display());
    }
}
