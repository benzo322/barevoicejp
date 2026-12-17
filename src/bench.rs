//! 軽量ベンチマーク (手動実行用)。
//!
//! 既定の `cargo test --locked` では走らず、`--ignored` を指定したときだけ
//! 実行する。詳細は `docs/development.md` を参照。
//!
//! 実行例:
//!   cargo test --release --locked bench_core -- --ignored --nocapture --test-threads=1
//!   BENCH_WAV=C:\path\to\voice.wav cargo test --release --locked bench_asr -- --ignored --nocapture --test-threads=1

use std::collections::hash_map::DefaultHasher;
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn env_usize(name: &str, default: usize) -> usize {
    env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

fn env_flag(name: &str) -> bool {
    matches!(
        env::var(name)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

struct WavData {
    samples: Vec<f32>,
    sample_rate: u32,
}

/// 16-bit PCM WAV を読み、モノラル f32 へ変換する。
fn read_wav(path: &Path) -> Result<WavData, String> {
    let bytes = fs::read(path).map_err(|exc| format!("{}: {exc}", path.display()))?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(format!("RIFF/WAVE ではありません: {}", path.display()));
    }
    let mut offset = 12usize;
    let mut channels = 1u16;
    let mut sample_rate = 0u32;
    let mut bits = 0u16;
    let mut format_tag = 0u16;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let start = offset + 8;
        if start + size > bytes.len() {
            return Err("WAV チャンクが途中で切れています".to_string());
        }
        match id {
            b"fmt " => {
                if size < 16 {
                    return Err("fmt チャンクが短すぎます".to_string());
                }
                format_tag = u16::from_le_bytes(bytes[start..start + 2].try_into().unwrap());
                channels = u16::from_le_bytes(bytes[start + 2..start + 4].try_into().unwrap());
                sample_rate = u32::from_le_bytes(bytes[start + 4..start + 8].try_into().unwrap());
                bits = u16::from_le_bytes(bytes[start + 14..start + 16].try_into().unwrap());
            }
            b"data" => {
                if format_tag != 1 || bits != 16 || channels == 0 {
                    return Err(format!(
                        "16-bit PCM mono/stereo のみ対応しています (format={format_tag}, bits={bits}, ch={channels})"
                    ));
                }
                let channel_count = channels as usize;
                let raw = bytes[start..start + size].as_chunks::<2>().0;
                let samples = if channel_count == 1 {
                    raw.iter()
                        .map(|[lo, hi]| i16::from_le_bytes([*lo, *hi]) as f32 / 32768.0)
                        .collect()
                } else {
                    raw.chunks(channel_count)
                        .map(|frame| {
                            let sum: f32 = frame
                                .iter()
                                .map(|[lo, hi]| i16::from_le_bytes([*lo, *hi]) as f32 / 32768.0)
                                .sum();
                            sum / frame.len() as f32
                        })
                        .collect()
                };
                return Ok(WavData {
                    samples,
                    sample_rate,
                });
            }
            _ => {}
        }
        offset = start + size + (size & 1);
    }
    Err("data チャンクが見つかりません".to_string())
}

/// ベンチ用の簡易線形リサンプル。
fn resample(samples: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || samples.is_empty() {
        return samples.to_vec();
    }
    let ratio = from as f64 / to as f64;
    let out_len = ((samples.len() as f64) / ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_len);
    for index in 0..out_len {
        let pos = index as f64 * ratio;
        let left = pos.floor() as usize;
        let frac = (pos - left as f64) as f32;
        let a = samples[left.min(samples.len() - 1)];
        let b = samples[(left + 1).min(samples.len() - 1)];
        out.push(a + (b - a) * frac);
    }
    out
}

fn prepare_wav(path: &Path, target_rate: u32, pad_silence_ms: u32) -> Result<Vec<f32>, String> {
    let data = read_wav(path)?;
    let mut samples = resample(&data.samples, data.sample_rate, target_rate);
    let pad_samples = (target_rate as u64 * u64::from(pad_silence_ms) / 1000) as usize;
    if pad_samples > 0 {
        let mut padded = Vec::with_capacity(samples.len() + pad_samples * 2);
        padded.resize(pad_samples, 0.0);
        padded.extend_from_slice(&samples);
        padded.resize(padded.len() + pad_samples, 0.0);
        samples = padded;
    }
    Ok(samples)
}

fn median_ms(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.total_cmp(b));
    values.get(values.len() / 2).copied().unwrap_or_default()
}

fn text_fingerprint(text: &str) -> (usize, u64) {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    (text.chars().count(), hasher.finish())
}

#[test]
#[ignore = "手動ベンチマーク (cargo test --release --locked bench_core -- --ignored --nocapture)"]
fn bench_core() {
    let root = root();

    // ---- テキスト整形 ----
    let raw = fs::read_to_string(root.join("tests/text_cases.json")).expect("評価ケース");
    let value: serde_json::Value = serde_json::from_str(&raw).expect("JSON");
    let cases: Vec<String> = value
        .as_array()
        .expect("配列")
        .iter()
        .map(|case| case["input"].as_str().expect("input").to_string())
        .collect();
    let long_text = cases
        .iter()
        .take(12)
        .cloned()
        .collect::<Vec<_>>()
        .join("。");
    let external = crate::text::load_external_replacements(&root.join("replacements.json"));
    let words = crate::text::load_words(&root.join("words.txt"));
    let config = crate::config::Config::default();
    let replacements: Vec<(String, String)> = config
        .replacements
        .iter()
        .chain(external.iter())
        .cloned()
        .collect();
    let formatter = crate::text::TextFormatter::new(
        &replacements,
        &words,
        config.fuzzy_threshold,
        true,
        true,
        true,
    );
    for case in &cases {
        let _ = formatter.format(case);
    }
    let iters = 30usize;
    let start = Instant::now();
    let mut checksum = 0usize;
    for _ in 0..iters {
        for case in &cases {
            checksum += formatter.format(case).len();
        }
    }
    println!(
        "BENCH text_cases_ms_per_pass={:.4} cases={} checksum={}",
        start.elapsed().as_secs_f64() * 1000.0 / iters as f64,
        cases.len(),
        checksum
    );

    let long_iters = 100usize;
    for _ in 0..5 {
        let _ = formatter.format(&long_text);
    }
    let start = Instant::now();
    let mut long_checksum = 0usize;
    for _ in 0..long_iters {
        long_checksum += formatter.format(&long_text).len();
    }
    println!(
        "BENCH text_long_ms_per_call={:.4} chars={} checksum={}",
        start.elapsed().as_secs_f64() * 1000.0 / long_iters as f64,
        long_text.chars().count(),
        long_checksum
    );

    // ---- IME キャッシュ ----
    let _ = crate::ime::reading("漢字");
    let ime_iters = 200_000usize;
    let start = Instant::now();
    let mut ime_hits = 0usize;
    for _ in 0..ime_iters {
        if crate::ime::reading("漢字").is_some() {
            ime_hits += 1;
        }
    }
    println!(
        "BENCH ime_cache_hit_ns={:.1} hits={}",
        start.elapsed().as_secs_f64() * 1e9 / ime_iters as f64,
        ime_hits
    );

    if env_flag("BENCH_IME_MISSES") {
        #[cfg(windows)]
        {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let lookups = env_usize("BENCH_IME_MISSES_COUNT", 10);
            let threads = 4usize;
            let start = Instant::now();
            std::thread::scope(|scope| {
                for thread_index in 0..threads {
                    scope.spawn(move || {
                        crate::ime::enable_real_ime_for_test();
                        for index in 0..lookups {
                            let text = format!("漢字{unique}{thread_index}{index}");
                            let _ = crate::ime::reading(&text);
                        }
                    });
                }
            });
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            let total = threads * lookups;
            println!(
                "BENCH ime_parallel_misses_ms={:.3} lookups={} per_lookup_ms={:.3}",
                elapsed,
                total,
                elapsed / total as f64
            );
        }
    } else {
        println!("BENCH ime_parallel_misses=skipped (BENCH_IME_MISSES=1 で実測)");
    }

    // ---- VAD ----
    let vad_config = crate::config::Config::default();
    let vad_model = root.join("assets/silero_vad.onnx");
    match crate::vad::Vad::create_with_model(&vad_config, &vad_model) {
        Ok(vad) => {
            drop(vad);
            let vad_iters = 10usize;
            let start = Instant::now();
            for _ in 0..vad_iters {
                let vad = crate::vad::Vad::create_with_model(&vad_config, &vad_model).expect("VAD");
                drop(vad);
            }
            println!(
                "BENCH vad_create_ms={:.3}",
                start.elapsed().as_secs_f64() * 1000.0 / vad_iters as f64
            );
            let vad = crate::vad::Vad::create_with_model(&vad_config, &vad_model).expect("VAD");
            let reset_iters = 10_000usize;
            let start = Instant::now();
            for _ in 0..reset_iters {
                vad.reset();
            }
            println!(
                "BENCH vad_reset_us={:.3}",
                start.elapsed().as_secs_f64() * 1e6 / reset_iters as f64
            );
        }
        Err(exc) => println!("BENCH vad=skipped ({exc})"),
    }
}

#[test]
#[ignore = "手動ベンチマーク (モデルと sherpa-onnx DLL が必要)"]
fn bench_asr() {
    let root = root();
    let model = env::var("BENCH_MODEL").unwrap_or_else(|_| "reazonspeech".to_string());
    let model_dir = env::var_os("BENCH_MODEL_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("models/sherpa-onnx-zipformer-ja-reazonspeech-2024-08-01"));
    let wav_path = env::var_os("BENCH_WAV")
        .map(PathBuf::from)
        .unwrap_or_else(|| model_dir.join("test_wavs/2.wav"));
    if !wav_path.is_file() {
        eprintln!(
            "BENCH asr=skipped (WAV が見つかりません: {})",
            wav_path.display()
        );
        return;
    }
    let sample_rate = 16_000u32;
    let pad_silence_ms = env::var("BENCH_PAD_SILENCE_MS")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0u32);
    let raw = prepare_wav(&wav_path, sample_rate, pad_silence_ms).expect("WAV を読めません");
    let pad_ms = env::var("BENCH_PAD_MS")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(crate::config::INFERENCE_PAD_MS);
    let processed = crate::audio::trim_and_pad(
        &raw,
        sample_rate,
        crate::config::TRIM_FRAME_MS,
        pad_ms,
        crate::config::TRIM_SILENCE_RMS_THRESHOLD,
    );
    println!(
        "BENCH wav={} raw_s={:.2} processed_s={:.2} reduction_pct={:.1} pad_ms={}",
        wav_path.display(),
        raw.len() as f64 / sample_rate as f64,
        processed.len() as f64 / sample_rate as f64,
        100.0 * (1.0 - processed.len() as f64 / raw.len() as f64),
        pad_ms
    );

    let thread_values: Vec<i32> = env::var("BENCH_THREADS")
        .unwrap_or_else(|_| "1,2,3,4".to_string())
        .split(',')
        .filter_map(|part| part.trim().parse().ok())
        .collect();
    let thread_values = if thread_values.is_empty() {
        vec![crate::config::DEFAULT_NUM_THREADS]
    } else {
        thread_values
    };
    let iterations = env_usize("BENCH_ITERATIONS", 3);
    let show_text = env_flag("BENCH_SHOW_TEXT");
    let mut reference_fp: Option<(i32, (usize, u64))> = None;

    for threads in thread_values {
        let config = crate::config::Config {
            model: model.clone(),
            model_dir_override: Some(model_dir.clone()),
            num_threads: threads,
            ..crate::config::Config::default()
        };
        let engine = match crate::engine::Engine::build(&config) {
            Ok(engine) => engine,
            Err(exc) => {
                println!("BENCH asr threads={threads} skipped ({exc})");
                continue;
            }
        };
        let run = |samples: &[f32]| -> (Vec<f64>, String) {
            let _ = engine.transcribe(samples);
            let mut times = Vec::with_capacity(iterations);
            let mut text = String::new();
            for _ in 0..iterations {
                let start = Instant::now();
                text = engine.transcribe(samples);
                times.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            (times, text)
        };
        let (raw_times, raw_text) = run(&raw);
        let (processed_times, processed_text) = run(&processed);
        let (chars, hash) = text_fingerprint(&processed_text);
        let raw_fp = text_fingerprint(&raw_text);
        let same_as_raw = processed_text == raw_text;
        let reference = reference_fp.unwrap_or((threads, (chars, hash)));
        let _ = reference;
        if reference_fp.is_none() {
            reference_fp = Some((threads, (chars, hash)));
        }
        println!(
            "BENCH asr threads={threads} raw_ms={:.1} processed_ms={:.1} chars={} hash={:016x} same_as_raw={} raw_chars={} raw_hash={:016x}",
            median_ms(raw_times),
            median_ms(processed_times),
            chars,
            hash,
            same_as_raw,
            raw_fp.0,
            raw_fp.1
        );
        if show_text {
            println!("BENCH asr threads={threads} processed_text={processed_text:?}");
        }
    }
}

#[test]
#[ignore = "IME 整形の内訳計測 (日本語 IME が必要)"]
fn bench_ime_format_cold() {
    #[cfg(windows)]
    crate::ime::enable_real_ime_for_test();
    let root = root();
    let external = crate::text::load_external_replacements(&root.join("replacements.json"));
    let words = crate::text::load_words(&root.join("words.txt"));
    let config = crate::config::Config::default();
    let replacements: Vec<(String, String)> = config
        .replacements
        .iter()
        .chain(external.iter())
        .cloned()
        .collect();
    let formatter = crate::text::TextFormatter::new(
        &replacements,
        &words,
        config.fuzzy_threshold,
        true,
        true,
        true,
    );
    let samples = [
        ("short10", "明日の会議は三時から"),
        (
            "long104",
            "今日は三時からオンラインで打ち合わせが入ってるから、その前に資料を準備して、先方へ確認の連絡を入れておいてください。来週の予定も一緒に見直しておきたいです。",
        ),
        (
            "mid42",
            "来週の打ち合わせでは先方の担当者へ資料を送付して確認をお願いします。",
        ),
    ];
    for (label, text) in samples {
        let preview_before = crate::ime::counters();
        let preview_started = Instant::now();
        let preview = formatter.format_cached_ime(text);
        let preview_ms = preview_started.elapsed().as_secs_f64() * 1000.0;
        let preview_after = crate::ime::counters();
        let before = crate::ime::counters();
        let started = Instant::now();
        let formatted = formatter.format(text);
        let format_ms = started.elapsed().as_secs_f64() * 1000.0;
        let after = crate::ime::counters();
        println!(
            "BENCH ime_format sample={label} chars={} preview_ms={:.2} preview_skipped={} format_ms={:.1} ime_ms={:.1} hits={} misses={} skipped={} same_preview={}",
            text.chars().count(),
            preview_ms,
            preview_after.skipped - preview_before.skipped,
            format_ms,
            after.lookup_ms - before.lookup_ms,
            after.hits - before.hits,
            after.misses - before.misses,
            after.skipped - before.skipped,
            preview == formatted
        );
    }
}
