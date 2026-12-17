//! 音声キャプチャ (cpal) と固定長リングバッファ。
//!
//! 常時 16kHz / mono / f32 で書き込み、押下時のサンプル位置から
//! プリロール分だけ巻き戻して切り出す。デバイスが 16kHz を直接
//! 受け付けない場合のみ、既定設定で開いて線形リサンプルする。

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::config::{
    AUDIO_SCRATCH_SAMPLES, AUDIO_STREAM_TIMEOUT_MS, AUTO_CUT_HOLD_MS, AUTO_CUT_LEVEL_PERCENT,
    Config, HIGHPASS_CUTOFF_HZ, MAX_INPUT_GAIN, MIN_INPUT_GAIN, MIN_RING_SECONDS, MS_PER_SECOND,
};

/// リサンプル時に余分に確保するサンプル数。
const RESAMPLER_RESERVE_SAMPLES: usize = 2;

/// リングバッファ読み取り時にロックを保持する 1 回あたりのサンプル数。
/// オーディオコールバックがロック待ちで周期を超えないよう小さく区切る。
const RING_READ_CHUNK_SAMPLES: usize = 1_024;

// ---------------------------------------------------------------------------
// 入力処理 (ゲイン・自動カット)
// ---------------------------------------------------------------------------
/// 入力ストリームへリアルタイムに反映する音量調整パラメータ。
pub(crate) struct AudioTuning {
    input_gain: AtomicU32,
}

impl AudioTuning {
    pub(crate) fn new(input_gain: f32) -> Self {
        let tuning = Self {
            input_gain: AtomicU32::new(0),
        };
        tuning.set(input_gain);
        tuning
    }

    /// スライダー操作などから即座に反映する (範囲外はクランプ)。
    pub(crate) fn set(&self, input_gain: f32) {
        let gain = if input_gain.is_finite() {
            input_gain.clamp(MIN_INPUT_GAIN, MAX_INPUT_GAIN)
        } else {
            1.0
        };
        self.input_gain.store(gain.to_bits(), Ordering::Relaxed);
    }

    fn gain(&self) -> f32 {
        f32::from_bits(self.input_gain.load(Ordering::Relaxed))
    }
}

/// 1 ストリーム分のハイパス・ゲイン・自動カット処理。
/// フィルタとホールド時間の状態を保持する。
struct InputProcessor {
    sample_rate: u32,
    highpass: Option<HighpassFilter>,
    hold_remaining: usize,
}

impl InputProcessor {
    fn new(sample_rate: u32, highpass: bool) -> Self {
        let sample_rate = sample_rate.max(1);
        Self {
            sample_rate,
            highpass: highpass.then(|| HighpassFilter::new(sample_rate as f64, HIGHPASS_CUTOFF_HZ)),
            hold_remaining: 0,
        }
    }

    fn hold_samples(&self) -> usize {
        (self.sample_rate as u64 * AUTO_CUT_HOLD_MS as u64 / MS_PER_SECOND) as usize
    }

    /// サンプルへハイパス・ゲインを掛けてクリップし、自動カットを適用する。
    /// 戻り値は自動カット後の RMS (入力レベル表示用)。
    fn process(&mut self, samples: &mut [f32], input_gain: f32) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        if let Some(filter) = &mut self.highpass {
            filter.process(samples);
        }
        let gain = if input_gain.is_finite() {
            input_gain.clamp(MIN_INPUT_GAIN, MAX_INPUT_GAIN)
        } else {
            1.0
        };
        for sample in samples.iter_mut() {
            *sample = (*sample * gain).clamp(-1.0, 1.0);
        }
        let rms = rms_of(samples);
        let threshold = auto_cut_threshold_rms();
        if rms >= threshold {
            self.hold_remaining = self.hold_samples();
            return rms;
        }
        let len = samples.len();
        if self.hold_remaining >= len {
            self.hold_remaining -= len;
            return rms;
        }
        if self.hold_remaining > 0 {
            let keep = self.hold_remaining;
            self.hold_remaining = 0;
            samples[keep..].fill(0.0);
            return rms_of(&samples[..keep]);
        }
        samples.fill(0.0);
        0.0
    }
}

/// メーター表示 (%) に対応する RMS しきい値。
///
/// UI 側は `sqrt(rms * 9)` を入力レベル (%) として描画するため、
/// 自動カット閾値も同じ正規化に合わせる。
pub(crate) fn auto_cut_threshold_rms() -> f32 {
    let normalized = (AUTO_CUT_LEVEL_PERCENT / 100.0).clamp(0.0, 1.0);
    (normalized * normalized) / 9.0
}

fn rms_of(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32).sqrt()
}

// ---------------------------------------------------------------------------
// リングバッファ
// ---------------------------------------------------------------------------
/// 常時書き込みの固定長リングバッファ。
///
/// `position()` は累積サンプル数を返すため、押下位置からの巻き戻しに使える。
pub(crate) struct RingBuffer {
    buffer: Vec<f32>,
    total: u64,
}

impl RingBuffer {
    /// 指定サンプル数 (最低 1) のバッファを作る。
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            buffer: vec![0.0; capacity.max(1)],
            total: 0,
        }
    }

    /// これまでに書き込んだ総サンプル数。
    pub(crate) fn position(&self) -> u64 {
        self.total
    }

    /// 内容と累積位置をリセットする (マイク再起動時)。
    fn clear(&mut self) {
        self.buffer.fill(0.0);
        self.total = 0;
    }

    /// 末尾にサンプルを追加する。容量を超えた分は古いものから捨てる。
    pub(crate) fn push(&mut self, samples: &[f32]) {
        let incoming = samples.len();
        if incoming == 0 {
            return;
        }
        let capacity = self.buffer.len();
        // 溢れた分は捨て、最後の capacity サンプルだけを保持する。
        let kept = if incoming > capacity {
            &samples[incoming - capacity..]
        } else {
            samples
        };
        let n = kept.len();
        let start = ((self.total + incoming as u64 - n as u64) % capacity as u64) as usize;
        let first = n.min(capacity - start);
        self.buffer[start..start + first].copy_from_slice(&kept[..first]);
        if n > first {
            self.buffer[..n - first].copy_from_slice(&kept[first..]);
        }
        self.total += incoming as u64;
    }

    /// 読み取り範囲 `[start, end)` の長さと切り詰め情報を返す。
    fn read_bounds(&self, start_sample: u64, end_sample: u64) -> Option<ReadBounds> {
        let capacity = self.buffer.len();
        let oldest = self.total.saturating_sub(capacity as u64);
        let start = start_sample.max(oldest);
        let end = end_sample.min(self.total);
        if end <= start {
            return None;
        }
        Some(ReadBounds {
            start,
            count: (end - start) as usize,
            capacity,
            oldest,
            total: self.total,
            truncated: start != start_sample || end != end_sample,
        })
    }

    /// テスト用: 単一ロックで `[start, end)` をコピーする。
    #[cfg(test)]
    fn read(&self, start_sample: u64, end_sample: u64) -> Vec<f32> {
        let capacity = self.buffer.len();
        let oldest = self.total.saturating_sub(capacity as u64);
        let start = start_sample.max(oldest);
        let end = end_sample.min(self.total);
        if end <= start {
            return Vec::new();
        }
        let truncated = start != start_sample || end != end_sample;
        let count = (end - start) as usize;
        let mut out = vec![0.0f32; count];
        let index = (start % capacity as u64) as usize;
        let first = count.min(capacity - index);
        out[..first].copy_from_slice(&self.buffer[index..index + first]);
        if count > first {
            out[first..].copy_from_slice(&self.buffer[..count - first]);
        }
        if truncated {
            crate::warn!(
                "音声バッファ範囲が不足 (要求 {}..{} / 利用可能 {}..{})",
                start_sample,
                end_sample,
                oldest,
                self.total
            );
        }
        out
    }
}

/// リング読み取りの境界情報。
struct ReadBounds {
    start: u64,
    count: usize,
    capacity: usize,
    oldest: u64,
    total: u64,
    truncated: bool,
}

/// `Mutex<RingBuffer>` からロック保持を短く区切って読み出す。
///
/// 推論ワーカーが長い発話を読むときも、オーディオコールバックがリングの
/// ロック待ちで詰まらないよう、分割してコピーする。読み取り中に再初期化や
/// 上書きが起きた場合は、その時点までのデータを返して警告する。
pub(crate) fn read_from_ring(
    ring: &Mutex<RingBuffer>,
    start_sample: u64,
    end_sample: u64,
) -> Vec<f32> {
    let bounds = {
        let guard = ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(bounds) = guard.read_bounds(start_sample, end_sample) else {
            return Vec::new();
        };
        bounds
    };
    let mut out = vec![0.0f32; bounds.count];
    let mut copied = 0usize;
    while copied < bounds.count {
        let chunk_len = (bounds.count - copied).min(RING_READ_CHUNK_SAMPLES);
        let guard = ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.buffer.len() != bounds.capacity {
            crate::warn!(
                "音声バッファが読み取り中に再初期化されました ({} / {} サンプル)",
                copied,
                bounds.count
            );
            out.truncate(copied);
            break;
        }
        let chunk_start = bounds.start + copied as u64;
        let chunk_end = chunk_start + chunk_len as u64;
        let oldest = guard.total.saturating_sub(guard.buffer.len() as u64);
        if chunk_end > guard.total || chunk_start < oldest {
            crate::warn!(
                "音声バッファが読み取り中に上書きされました ({} / {} サンプル)",
                copied,
                bounds.count
            );
            out.truncate(copied);
            break;
        }
        let capacity = guard.buffer.len();
        let index = (chunk_start % capacity as u64) as usize;
        let first = chunk_len.min(capacity - index);
        out[copied..copied + first].copy_from_slice(&guard.buffer[index..index + first]);
        if chunk_len > first {
            out[copied + first..copied + chunk_len]
                .copy_from_slice(&guard.buffer[..chunk_len - first]);
        }
        copied += chunk_len;
    }
    if bounds.truncated && copied == bounds.count {
        crate::warn!(
            "音声バッファ範囲が不足 (要求 {}..{} / 利用可能 {}..{})",
            start_sample,
            end_sample,
            bounds.oldest,
            bounds.total
        );
    }
    out
}

// ---------------------------------------------------------------------------
// リサンプラ (16kHz を直接開けなかった場合のみ使用)
// ---------------------------------------------------------------------------
/// 入力を出力レートへ線形補間するストリーミングリサンプラ。
struct LinearResampler {
    step: f64,
    position: f64,
    previous: f32,
    started: bool,
}

impl LinearResampler {
    fn new(input_rate: u32, output_rate: u32) -> Self {
        Self {
            step: input_rate as f64 / output_rate as f64,
            position: 0.0,
            previous: 0.0,
            started: false,
        }
    }

    /// 入力を出力レートへ変換し、`out` を置き換える。
    fn process_into(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        if input.is_empty() {
            return;
        }
        let length = input.len() as f64;
        out.reserve((input.len() as f64 / self.step) as usize + RESAMPLER_RESERVE_SAMPLES);
        while self.position < length {
            let index = self.position.floor() as usize;
            let fraction = (self.position - index as f64) as f32;
            let (a, b) = if index == 0 {
                let a = if self.started {
                    self.previous
                } else {
                    input[0]
                };
                (a, input[0])
            } else {
                (input[index - 1], input[index])
            };
            out.push(a + (b - a) * fraction);
            self.position += self.step;
        }
        self.position -= length;
        self.previous = *input.last().unwrap_or(&0.0);
        self.started = true;
    }
}

// ---------------------------------------------------------------------------
// キャプチャ本体
// ---------------------------------------------------------------------------
/// マイク入力ストリームと共有リングバッファ。
///
/// `cpal::Stream` は `Send` ではないため、この構造体はメインスレッドで保持する。
/// ワーカーは [`AudioCapture::ring`] の `Arc` 経由でサンプルを読む。
pub(crate) struct AudioCapture {
    xruns: Arc<AtomicU64>,
    tuning: Arc<AudioTuning>,
    /// ストリームを生かしておくためだけに保持する。
    _stream: cpal::Stream,
}

impl AudioCapture {
    /// 既定 (または `--device` 指定) の入力デバイスを開いて録音を開始する。
    ///
    /// `ring` と `level` は呼び出し側が用意する。設定画面からマイクを
    /// 切り替えるときも同じバッファを再利用する。
    pub(crate) fn start(
        config: &Config,
        ring: Arc<Mutex<RingBuffer>>,
        level: Arc<AtomicU32>,
    ) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = select_device(&host, config.device.as_deref())?;
        let name = device.name().unwrap_or_else(|_| "?".to_string());

        let chosen = choose_config(&device, config.sample_rate)?;
        let input_rate = chosen.sample_rate().0;
        let channels = chosen.channels() as usize;
        let sample_format = chosen.sample_format();

        crate::info!(
            "マイク: [{}] {} ({} Hz, {} ch, {:?})",
            config.device.as_deref().unwrap_or("default"),
            name,
            input_rate,
            channels,
            sample_format
        );
        if input_rate != config.sample_rate {
            crate::warn!(
                "{} Hz を直接開けないため、{} Hz で取得して {} Hz へリサンプルします",
                config.sample_rate,
                input_rate,
                config.sample_rate
            );
        }

        let capacity =
            (config.sample_rate as f32 * config.ring_seconds).max(MIN_RING_SECONDS) as usize;
        {
            let mut buffer = ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if buffer.buffer.len() != capacity {
                *buffer = RingBuffer::new(capacity);
            } else {
                buffer.clear();
            }
        }
        level.store(0.0f32.to_bits(), Ordering::Relaxed);
        let xruns = Arc::new(AtomicU64::new(0));
        let tuning = Arc::new(AudioTuning::new(config.input_gain));

        let spec = cpal::StreamConfig {
            channels: chosen.channels(),
            sample_rate: chosen.sample_rate(),
            buffer_size: cpal::BufferSize::Fixed(config.block_size),
        };

        let layout = StreamLayout {
            channels,
            input_rate,
            output_rate: config.sample_rate,
            highpass: config.highpass,
        };
        let stream = match build_for_format(
            &device,
            &spec,
            sample_format,
            layout,
            &ring,
            &level,
            &xruns,
            &tuning,
        ) {
            Ok(stream) => stream,
            Err(exc) => {
                crate::debug!(
                    "固定ブロックサイズ {} frames で開始できないため既定値を使います: {exc}",
                    config.block_size
                );
                let spec = cpal::StreamConfig {
                    buffer_size: cpal::BufferSize::Default,
                    ..spec
                };
                build_for_format(
                    &device,
                    &spec,
                    sample_format,
                    layout,
                    &ring,
                    &level,
                    &xruns,
                    &tuning,
                )
                .map_err(|exc| {
                        format!(
                            "マイク入力ストリームを開始できません。\n\
                             \x20 16kHz / mono / float32 に対応したデバイスか確認してください。\n\
                             \x20 --list-devices で別デバイスを確認し、--device N を指定できます。\n\
                             \x20 詳細: {exc}"
                        )
                    },
                )?
            }
        };

        stream
            .play()
            .map_err(|exc| format!("録音ストリームを開始できません: {exc}"))?;
        crate::info!(
            "録音ストリーム開始 ({} Hz, mono, float32)",
            config.sample_rate
        );

        Ok(Self {
            xruns,
            tuning,
            _stream: stream,
        })
    }

    /// ストリームエラー回数。デバッグログ用。
    pub(crate) fn xruns(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.xruns)
    }

    /// ゲインを再生中のストリームへ即座に反映する。
    pub(crate) fn set_tuning(&self, input_gain: f32) {
        self.tuning.set(input_gain);
    }
}

/// 要求レートで開ける mono/f32 設定を優先し、無ければ対応形式の範囲から選ぶ。
///
/// マルチチャンネルは callback でモノラルへダウンミックスするため、
/// レート・サンプル形式が対応していればチャンネル数が2以上でも使える。
fn choose_config(device: &cpal::Device, rate: u32) -> Result<cpal::SupportedStreamConfig, String> {
    let ranges: Vec<_> = device
        .supported_input_configs()
        .map(|ranges| ranges.collect())
        .unwrap_or_default();
    let pick = |exact_rate: bool| {
        ranges
            .iter()
            .filter(|range| supported_sample_format(range.sample_format()))
            .filter(|range| {
                !exact_rate
                    || (range.min_sample_rate().0 <= rate && rate <= range.max_sample_rate().0)
            })
            .min_by_key(|range| {
                (
                    range.channels() != 1,
                    format_priority(range.sample_format()),
                )
            })
            .and_then(|range| {
                let chosen = if exact_rate {
                    rate
                } else {
                    rate.clamp(range.min_sample_rate().0, range.max_sample_rate().0)
                };
                range.try_with_sample_rate(cpal::SampleRate(chosen))
            })
    };
    if let Some(config) = pick(true).or_else(|| pick(false)) {
        return Ok(config);
    }
    let default = device
        .default_input_config()
        .map_err(|exc| format!("入力デバイスの既定設定を取得できません: {exc}"))?;
    if !supported_sample_format(default.sample_format()) {
        return Err(format!(
            "入力デバイスの既定サンプル形式 {:?} は未対応です。\
             対応形式: f32 / i16 / u16 / i32 / f64",
            default.sample_format()
        ));
    }
    Ok(default)
}

fn supported_sample_format(format: cpal::SampleFormat) -> bool {
    matches!(
        format,
        cpal::SampleFormat::F32
            | cpal::SampleFormat::I16
            | cpal::SampleFormat::U16
            | cpal::SampleFormat::I32
            | cpal::SampleFormat::F64
    )
}

fn format_priority(format: cpal::SampleFormat) -> u8 {
    match format {
        cpal::SampleFormat::F32 => 0,
        cpal::SampleFormat::I16 => 1,
        cpal::SampleFormat::U16 => 2,
        cpal::SampleFormat::I32 => 3,
        cpal::SampleFormat::F64 => 4,
        _ => u8::MAX,
    }
}

/// 番号または名前の一部から入力デバイスを選ぶ。未指定なら既定デバイス。
fn select_device(host: &cpal::Host, spec: Option<&str>) -> Result<cpal::Device, String> {
    let Some(spec) = spec else {
        return host.default_input_device().ok_or_else(|| {
            "入力デバイスが見つかりません。--list-devices で確認してください。".to_string()
        });
    };
    let spec = spec.trim();

    if let Ok(index) = spec.parse::<usize>() {
        // 設定画面の一覧は input_devices() と同じ並び。出力デバイスを
        // 含む devices() を使うと番号がずれて別のマイクを開いてしまう。
        let devices: Vec<cpal::Device> = host
            .input_devices()
            .map_err(|exc| format!("入力デバイス一覧を取得できません: {exc}"))?
            .collect();
        return devices.into_iter().nth(index).ok_or_else(|| {
            format!("デバイス番号 {index} が見つかりません。--list-devices で確認してください。")
        });
    }

    let needle = spec.to_lowercase();
    let mut matches = Vec::new();
    let devices = host
        .input_devices()
        .map_err(|exc| format!("入力デバイス一覧を取得できません: {exc}"))?;
    for device in devices {
        let Ok(name) = device.name() else {
            continue;
        };
        if name.to_lowercase().contains(&needle) {
            matches.push((name, device));
        }
    }
    if matches.is_empty() {
        return Err(format!(
            "名前に '{spec}' を含む入力デバイスがありません。--list-devices で確認してください。"
        ));
    }
    if matches.len() > 1 {
        crate::warn!(
            "デバイス名が複数一致しました。最初のものを使います: {}",
            matches
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(matches.remove(0).1)
}

/// 入力ストリームのチャンネル数とサンプルレート。
#[derive(Clone, Copy)]
struct StreamLayout {
    channels: usize,
    input_rate: u32,
    output_rate: u32,
    highpass: bool,
}

/// デバイスのサンプル形式に応じて入力ストリームを構築する。
#[allow(clippy::too_many_arguments)]
fn build_for_format(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    format: cpal::SampleFormat,
    layout: StreamLayout,
    ring: &Arc<Mutex<RingBuffer>>,
    level: &Arc<AtomicU32>,
    xruns: &Arc<AtomicU64>,
    tuning: &Arc<AudioTuning>,
) -> Result<cpal::Stream, cpal::BuildStreamError> {
    match format {
        cpal::SampleFormat::F32 => {
            build_typed::<f32>(device, config, layout, ring, level, xruns, tuning)
        }
        cpal::SampleFormat::I16 => {
            build_typed::<i16>(device, config, layout, ring, level, xruns, tuning)
        }
        cpal::SampleFormat::U16 => {
            build_typed::<u16>(device, config, layout, ring, level, xruns, tuning)
        }
        cpal::SampleFormat::I32 => {
            build_typed::<i32>(device, config, layout, ring, level, xruns, tuning)
        }
        cpal::SampleFormat::F64 => {
            build_typed::<f64>(device, config, layout, ring, level, xruns, tuning)
        }
        _ => Err(cpal::BuildStreamError::StreamConfigNotSupported),
    }
}

/// 1 フレーム内の全チャンネルを平均してモノラル f32 にする。
fn downmix_frame<T>(frame: &[T]) -> f32
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    if frame.is_empty() {
        return 0.0;
    }
    let sum: f32 = frame
        .iter()
        .map(|sample| <f32 as cpal::Sample>::from_sample(*sample))
        .sum();
    sum / frame.len() as f32
}

/// サンプル型 `T` を f32 に変換し、必要なら出力レートへリサンプルしてリングへ書く。
fn build_typed<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    layout: StreamLayout,
    ring: &Arc<Mutex<RingBuffer>>,
    level: &Arc<AtomicU32>,
    xruns: &Arc<AtomicU64>,
    tuning: &Arc<AudioTuning>,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    let ring = Arc::clone(ring);
    let level = Arc::clone(level);
    let error_xruns = Arc::clone(xruns);
    let tuning = Arc::clone(tuning);
    let channels = layout.channels.max(1);
    let mut processor = InputProcessor::new(layout.input_rate, layout.highpass);
    let mut resampler = (layout.input_rate != layout.output_rate)
        .then(|| LinearResampler::new(layout.input_rate, layout.output_rate));
    let mut mono: Vec<f32> = Vec::with_capacity(AUDIO_SCRATCH_SAMPLES);
    let mut resampled: Vec<f32> = Vec::with_capacity(AUDIO_SCRATCH_SAMPLES);
    let mut smoothed = 0.0f32;

    device.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], _info: &cpal::InputCallbackInfo| {
            mono.clear();
            mono.reserve(data.len() / channels + 1);
            let mut index = 0;
            while index < data.len() {
                let end = (index + channels).min(data.len());
                mono.push(downmix_frame(&data[index..end]));
                index += channels;
            }
            let rms = processor.process(&mut mono, tuning.gain());
            // 声の立ち上がりへ即座に追従し、無音へも素早く戻す。
            // ここで強く平滑化しすぎると、バーが声より遅れて見える。
            let coefficient = if rms > smoothed { 0.88 } else { 0.30 };
            smoothed += (rms - smoothed) * coefficient;
            level.store(smoothed.to_bits(), Ordering::Relaxed);

            match &mut resampler {
                Some(resampler) => {
                    resampler.process_into(&mono, &mut resampled);
                    let mut ring = ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    ring.push(&resampled);
                }
                None => {
                    let mut ring = ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    ring.push(&mono);
                }
            }
        },
        move |err| {
            error_xruns.fetch_add(1, Ordering::Relaxed);
            crate::debug!("オーディオストリームエラー: {err}");
        },
        Some(Duration::from_millis(AUDIO_STREAM_TIMEOUT_MS)),
    )
}

// ---------------------------------------------------------------------------
// 前処理
// ---------------------------------------------------------------------------
/// 2 次バターワースハイパス (scipy の `butter(2, cutoff, "highpass")` 相当)。
///
/// ストリーム中は状態を保持したまま連続適用し、低域ノイズをゲート判定と
/// 推論の前段で落とす。
struct HighpassFilter {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl HighpassFilter {
    fn new(sample_rate: f64, cutoff_hz: f64) -> Self {
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let w0 = 2.0 * std::f64::consts::PI * cutoff_hz / sample_rate.max(1.0);
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos) / 2.0) / a0,
            b1: (-(1.0 + cos)) / a0,
            b2: ((1.0 + cos) / 2.0) / a0,
            a1: (-2.0 * cos) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn process(&mut self, samples: &mut [f32]) {
        for sample in samples {
            let x = *sample as f64;
            let y = self.b0 * x + self.z1;
            self.z1 = self.b1 * x - self.a1 * y + self.z2;
            self.z2 = self.b2 * x - self.a2 * y;
            *sample = y as f32;
        }
    }
}

/// 推論入力の先頭・末尾の無音をフレーム単位で切り詰め、前後へ無音を足す。
///
/// 無音判定は短いフレームの RMS で行い、語頭・語尾を削りすぎないよう
/// 音素の欠落防止に十分なパディングを付ける。すべて無音ならパディング分
/// だけのゼロ列を返す。
pub(crate) fn trim_and_pad(
    samples: &[f32],
    sample_rate: u32,
    frame_ms: u32,
    pad_ms: u32,
    silence_rms: f32,
) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    let rate = u64::from(sample_rate.max(1));
    let frame_samples = (rate * u64::from(frame_ms) / MS_PER_SECOND).max(1) as usize;
    let pad_samples = (rate * u64::from(pad_ms) / MS_PER_SECOND) as usize;
    let threshold = if silence_rms.is_finite() {
        silence_rms.max(0.0)
    } else {
        0.0
    };
    let threshold_sq = threshold * threshold;

    let mut first_active = None;
    let mut last_active = None;
    for (index, frame) in samples.chunks(frame_samples).enumerate() {
        let mean_sq = frame.iter().map(|sample| sample * sample).sum::<f32>() / frame.len() as f32;
        if mean_sq >= threshold_sq {
            first_active.get_or_insert(index);
            last_active = Some(index);
        }
    }

    let Some(first_frame) = first_active else {
        return vec![0.0; pad_samples * 2];
    };
    let last_frame = last_active.unwrap_or(first_frame);
    let start = first_frame * frame_samples;
    let end = ((last_frame + 1) * frame_samples).min(samples.len());
    let speech = &samples[start..end];
    let mut out = Vec::with_capacity(pad_samples * 2 + speech.len());
    out.resize(pad_samples, 0.0);
    out.extend_from_slice(speech);
    out.resize(out.len() + pad_samples, 0.0);
    out
}

// ---------------------------------------------------------------------------
// デバイス一覧
// ---------------------------------------------------------------------------
/// 設定画面へ渡す入力デバイス。
pub(crate) struct InputDeviceInfo {
    pub(crate) name: String,
    pub(crate) is_default: bool,
}

/// 設定画面向けの入力デバイス一覧と、Windows の既定デバイス名。
///
/// `devices` の並び順は `select_device` の番号指定と一致する。
pub(crate) struct InputDeviceList {
    pub(crate) default_name: Option<String>,
    pub(crate) devices: Vec<InputDeviceInfo>,
}

/// 入力デバイスと既定デバイス名を列挙する。
pub(crate) fn input_device_list() -> InputDeviceList {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|device| device.name().ok());
    let mut default_marked = false;
    let devices = match host.input_devices() {
        Ok(devices) => devices
            .enumerate()
            .map(|(index, device)| {
                let name = device
                    .name()
                    .unwrap_or_else(|_| format!("入力デバイス {}", index + 1));
                let is_default = !default_marked
                    && default_name
                        .as_deref()
                        .is_some_and(|value| value == name.as_str());
                if is_default {
                    default_marked = true;
                }
                InputDeviceInfo { name, is_default }
            })
            .collect(),
        Err(exc) => {
            crate::warn!("入力デバイス一覧を取得できません: {exc}");
            Vec::new()
        }
    };
    InputDeviceList {
        default_name,
        devices,
    }
}

/// 入力可能なデバイスを列挙して標準出力へ表示する。
///
/// 戻り値はプロセス終了コード (1 台以上見つかれば 0)。
pub(crate) fn list_input_devices() -> i32 {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|device| device.name().ok());
    let devices: Vec<cpal::Device> = match host.input_devices() {
        Ok(devices) => devices.collect(),
        Err(exc) => {
            crate::error!("オーディオデバイスを取得できません: {exc}");
            return 1;
        }
    };

    println!("入力デバイス:");
    let mut found = false;
    for (index, device) in devices.iter().enumerate() {
        let Ok(ranges) = device.supported_input_configs() else {
            continue;
        };
        let ranges: Vec<_> = ranges.collect();
        if ranges.is_empty() {
            continue;
        }
        found = true;
        let name = device.name().unwrap_or_else(|_| "?".to_string());
        let channels = ranges
            .iter()
            .map(|range| range.channels())
            .max()
            .unwrap_or(0);
        let rate = device
            .default_input_config()
            .map(|config| config.sample_rate().0)
            .unwrap_or(0);
        let mark = if default_name.as_deref() == Some(name.as_str()) {
            "*"
        } else {
            " "
        };
        println!("{mark} {index:2}: {name} (input ch={channels}, default={rate} Hz)");
    }
    if !found {
        println!("  (入力デバイスが見つかりません)");
    }
    println!("  * = 既定の入力デバイス");
    if found { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_ring_read_matches_wrapped_single_read() {
        let mut ring = RingBuffer::new(10_000);
        let values: Vec<f32> = (0..25_000).map(|value| value as f32).collect();
        ring.push(&values);
        let expected = ring.read(15_123, 24_900);
        let truncated = ring.read(10_000, 25_000);
        let ring = Mutex::new(ring);
        assert_eq!(read_from_ring(&ring, 15_123, 24_900), expected);
        assert_eq!(read_from_ring(&ring, 10_000, 25_000), truncated);
        assert!(read_from_ring(&ring, 9_000, 9_500).is_empty());
    }

    #[test]
    fn ring_buffer_wraps_and_truncates() {
        let mut ring = RingBuffer::new(8);
        ring.push(&[1.0, 2.0, 3.0]);
        assert_eq!(ring.position(), 3);
        assert_eq!(ring.read(0, 3), vec![1.0, 2.0, 3.0]);

        ring.push(&[4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0]);
        assert_eq!(ring.position(), 10);
        // 10 - 8 = 2 が最古
        assert_eq!(
            ring.read(0, 10),
            vec![3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0]
        );
        assert_eq!(ring.read(8, 10), vec![9.0, 10.0]);

        ring.push(&(0..16).map(|value| value as f32).collect::<Vec<_>>());
        assert_eq!(ring.position(), 26);
        assert_eq!(
            ring.read(18, 26),
            vec![8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0]
        );
    }

    #[test]
    fn resampler_preserves_length_roughly() {
        let mut resampler = LinearResampler::new(48_000, 16_000);
        let input: Vec<f32> = (0..4800).map(|index| index as f32).collect();
        let mut out = Vec::new();
        resampler.process_into(&input, &mut out);
        assert!((out.len() as i64 - 1600).abs() <= 1);
    }

    #[test]
    fn highpass_removes_dc() {
        let mut samples = vec![0.5f32; 16_000];
        HighpassFilter::new(16_000.0, 80.0).process(&mut samples);
        let tail = &samples[8_000..];
        let mean = tail.iter().sum::<f32>() / tail.len() as f32;
        assert!(mean.abs() < 1e-3, "mean={mean}");
    }

    #[test]
    fn highpass_runs_before_gate_and_rejects_dc() {
        let mut processor = InputProcessor::new(16_000, true);
        let mut block = vec![0.08f32; 160];
        // 2 秒分流してフィルタを定常状態にする。
        for _ in 0..200 {
            let _ = processor.process(&mut block, 1.0);
            block.fill(0.08);
        }
        let level = processor.process(&mut block, 1.0);
        assert_eq!(level, 0.0, "DC がゲートを通過している");
        assert!(block.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn input_gain_amplifies_and_clamps_samples() {
        let mut processor = InputProcessor::new(16_000, false);
        let mut samples = vec![0.25, -0.25, 0.6, -0.6];
        let level = processor.process(&mut samples, 2.0);
        assert!((samples[0] - 0.5).abs() < 1e-6);
        assert!((samples[1] + 0.5).abs() < 1e-6);
        assert!((samples[2] - 1.0).abs() < 1e-6);
        assert!((samples[3] + 1.0).abs() < 1e-6);
        let expected_rms = ((0.5f32 * 0.5 + 0.5 * 0.5 + 1.0 + 1.0) / 4.0).sqrt();
        assert!((level - expected_rms).abs() < 1e-6);

        // ゲイン自体も範囲内へクランプされる (3.0 が上限)。
        let mut samples = vec![0.2, 0.2];
        processor.process(&mut samples, 10.0);
        assert!((samples[0] - 0.6).abs() < 1e-6);
        let mut samples = vec![0.5];
        processor.process(&mut samples, 0.01);
        assert!((samples[0] - 0.1).abs() < 1e-6);
    }

    #[test]
    fn auto_cut_holds_for_250ms_then_mutes() {
        let mut processor = InputProcessor::new(1_000, false);
        let mut loud = vec![0.08f32; 10];
        let level = processor.process(&mut loud, 1.0);
        assert!(level > 0.0);
        assert!(loud.iter().all(|sample| *sample > 0.0));

        // 250ms 分 (10ms ブロック × 25) はカットせず通す。
        for _ in 0..25 {
            let mut quiet = vec![0.001f32; 10];
            let level = processor.process(&mut quiet, 1.0);
            assert!((level - 0.001).abs() < 1e-6);
            assert!(quiet.iter().all(|sample| *sample > 0.0));
        }
        // 次のブロックから無音 (0.0) として扱う。
        let mut quiet = vec![0.001f32; 10];
        let level = processor.process(&mut quiet, 1.0);
        assert_eq!(level, 0.0);
        assert!(quiet.iter().all(|sample| *sample == 0.0));

        // 再び閾値以上になれば通す。
        let mut loud = vec![0.08f32; 10];
        let level = processor.process(&mut loud, 1.0);
        assert!(level > 0.0);
        assert!(loud.iter().all(|sample| *sample > 0.0));
    }

    #[test]
    fn auto_cut_cuts_tail_within_block_after_hold() {
        let mut processor = InputProcessor::new(1_000, false);
        let mut loud = vec![0.08f32; 10];
        processor.process(&mut loud, 1.0);

        // 250ms を超える 300ms ブロックでは、先頭 250 サンプルだけ通す。
        let mut quiet = vec![0.001f32; 300];
        let level = processor.process(&mut quiet, 1.0);
        assert!(quiet[..250].iter().all(|sample| *sample == 0.001));
        assert!(quiet[250..].iter().all(|sample| *sample == 0.0));
        let expected = (0.001f32 * 0.001 * 250.0 / 250.0).sqrt();
        assert!((level - expected).abs() < 1e-6);
    }

    #[test]
    fn trim_and_pad_strips_silence_and_adds_boundaries() {
        let sample_rate = 16_000;
        let mut input = vec![0.0001f32; 1_600];
        input.extend(std::iter::repeat_n(0.02f32, 3_200));
        input.extend(std::iter::repeat_n(0.0f32, 1_600));
        let original = input.clone();

        let output = trim_and_pad(&input, sample_rate, 10, 150, 5.0e-4);
        // 150ms padding + 200ms speech + 150ms padding。
        assert_eq!(output.len(), 2_400 + 3_200 + 2_400);
        assert!(output[..2_400].iter().all(|sample| *sample == 0.0));
        assert!(output[2_400..5_600].iter().all(|sample| *sample == 0.02));
        assert!(output[5_600..].iter().all(|sample| *sample == 0.0));
        assert_eq!(input, original, "入力バッファを書き換えている");
    }

    #[test]
    fn trim_and_pad_returns_padded_silence_for_silent_input() {
        let input = vec![0.0f32; 3_200];
        let output = trim_and_pad(&input, 16_000, 10, 150, 5.0e-4);
        assert_eq!(output.len(), 4_800);
        assert!(output.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn downmix_frame_averages_all_channels() {
        assert!((downmix_frame(&[0.2f32, 0.6]) - 0.4).abs() < 1e-6);
        assert!((downmix_frame(&[-0.5f32, 0.0, 0.5, 1.0]) - 0.25).abs() < 1e-6);
        assert!((downmix_frame(&[0.75f32]) - 0.75).abs() < 1e-6);
        assert_eq!(downmix_frame::<f32>(&[]), 0.0);
    }

    #[test]
    fn sample_format_policy_matches_typed_builders() {
        for format in [
            cpal::SampleFormat::F32,
            cpal::SampleFormat::I16,
            cpal::SampleFormat::U16,
            cpal::SampleFormat::I32,
            cpal::SampleFormat::F64,
        ] {
            assert!(supported_sample_format(format), "{format:?} が除外された");
        }
        for format in [
            cpal::SampleFormat::I8,
            cpal::SampleFormat::I24,
            cpal::SampleFormat::I64,
            cpal::SampleFormat::U8,
            cpal::SampleFormat::U32,
            cpal::SampleFormat::U64,
        ] {
            assert!(!supported_sample_format(format), "{format:?} が許可された");
        }
        assert_eq!(
            format_priority(cpal::SampleFormat::F32),
            0,
            "f32 を最優先にする"
        );
    }

    #[test]
    fn auto_cut_compares_post_gain_rms() {
        // ゲイン適用前はしきい値未満でも、3 倍すると超える入力。
        let threshold = auto_cut_threshold_rms();
        assert!(0.002 < threshold);
        let mut processor = InputProcessor::new(1_000, false);
        let mut samples = vec![0.002f32; 10];
        let level = processor.process(&mut samples, 3.0);
        assert!(level > 0.0);
        assert!(samples.iter().all(|sample| *sample > 0.0));
        assert!((level - 0.006).abs() < 1e-6);
    }
}

#[cfg(test)]
mod bench_audio {
    use super::*;
    use std::time::Instant;

    #[test]
    #[ignore = "手動ベンチマーク (cargo test --release --locked bench_audio -- --ignored --nocapture)"]
    fn bench_audio() {
        let rate = 16_000u32;
        let mut samples = Vec::with_capacity(rate as usize * 5);
        for index in 0..rate as usize * 5 {
            let t = index as f32 / rate as f32;
            samples.push((t * 440.0 * std::f32::consts::TAU).sin() * 0.02);
        }

        let iters = 20usize;
        let mut filtered = samples.clone();
        let mut filter = HighpassFilter::new(rate as f64, HIGHPASS_CUTOFF_HZ);
        let start = Instant::now();
        for _ in 0..iters {
            filter.process(&mut filtered);
        }
        println!(
            "BENCH highpass_stateful_ms_per_5s={:.4}",
            start.elapsed().as_secs_f64() * 1000.0 / iters as f64
        );

        for highpass in [false, true] {
            let mut processor = InputProcessor::new(rate, highpass);
            let mut blocks = samples.clone();
            let starts = 30usize;
            let start = Instant::now();
            for _ in 0..starts {
                for block in blocks.chunks_mut(256) {
                    let _ = processor.process(block, 1.0);
                }
            }
            println!(
                "BENCH callback_highpass_{}_ms_per_5s={:.4} blocks={}",
                highpass,
                start.elapsed().as_secs_f64() * 1000.0 / starts as f64,
                blocks.len().div_ceil(256)
            );
        }

        let rate_usize = rate as usize;
        let mut five = Vec::with_capacity(rate_usize * 5);
        five.resize(rate_usize, 0.0);
        for index in 0..rate_usize * 3 {
            let t = index as f32 / rate as f32;
            five.push((t * 440.0 * std::f32::consts::TAU).sin() * 0.02);
        }
        five.resize(five.len() + rate_usize, 0.0);
        for pad_ms in [100u32, 150u32] {
            let iterations = 100usize;
            let start = Instant::now();
            let mut out_len = 0usize;
            for _ in 0..iterations {
                out_len = trim_and_pad(&five, rate, 10, pad_ms, 5.0e-4).len();
            }
            println!(
                "BENCH trim_5s_pad{}_ms={:.4} in_samples={} out_samples={} out_s={:.2}",
                pad_ms,
                start.elapsed().as_secs_f64() * 1000.0 / iterations as f64,
                five.len(),
                out_len,
                out_len as f64 / rate as f64
            );
        }

        let mut tight = Vec::with_capacity(rate_usize * 3);
        tight.resize(rate_usize / 5, 0.0);
        for index in 0..rate_usize {
            let t = index as f32 / rate as f32;
            tight.push((t * 440.0 * std::f32::consts::TAU).sin() * 0.02);
        }
        tight.resize(tight.len() + (rate_usize as f32 * 0.08) as usize, 0.0);
        let iterations = 100usize;
        let start = Instant::now();
        let mut tight_out = 0usize;
        for _ in 0..iterations {
            tight_out = trim_and_pad(&tight, rate, 10, 150, 5.0e-4).len();
        }
        println!(
            "BENCH trim_1_28s_ms={:.4} in_samples={} out_samples={} out_s={:.2}",
            start.elapsed().as_secs_f64() * 1000.0 / iterations as f64,
            tight.len(),
            tight_out,
            tight_out as f64 / rate as f64
        );
    }
}
