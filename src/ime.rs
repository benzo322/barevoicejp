//! Windows IME (IFELanguage) を使った漢字の読み取得。
//!
//! 辞書の単語だけ登録した漢字語や、認識結果に含まれる漢字の誤変換を
//! カタカナ読みへ開くために使う。IFELanguage は日本語 IME が入っている
//! Windows でのみ動く。失敗した場合は `None` を返し、呼び出し側は
//! 漢字のまま照合する。

use std::collections::HashMap;
#[cfg(windows)]
use std::sync::mpsc;
use std::sync::{LazyLock, Mutex};
#[cfg(windows)]
use std::thread;
use std::time::Instant;

#[cfg(windows)]
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSIDFromProgID, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
#[cfg(windows)]
use windows::Win32::UI::Input::Ime::IFELanguage;
#[cfg(windows)]
use windows::core::{BSTR, IUnknown, w};

/// 同じ文字列の読みを何度も IME へ問い合わせないための上限。
const CACHE_LIMIT: usize = 2_048;

/// 読み取得の統計。ワーカースレッド単位で集計し、テレメトリへ渡す。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ImeCounters {
    pub(crate) hits: u64,
    pub(crate) misses: u64,
    /// キャッシュ限定取得で見つからず、IME 呼び出しを省略した回数。
    pub(crate) skipped: u64,
    /// 実際に IME へ問い合わせた時間 (ms)。
    pub(crate) lookup_ms: f64,
}

thread_local! {
    static COUNTERS: std::cell::Cell<ImeCounters> =
        const { std::cell::Cell::new(ImeCounters { hits: 0, misses: 0, skipped: 0, lookup_ms: 0.0 }) };
}

fn note_hit() {
    COUNTERS.with(|cell| {
        let mut counters = cell.get();
        counters.hits += 1;
        cell.set(counters);
    });
}

fn note_skip() {
    COUNTERS.with(|cell| {
        let mut counters = cell.get();
        counters.skipped += 1;
        cell.set(counters);
    });
}

fn note_miss(lookup_ms: f64) {
    COUNTERS.with(|cell| {
        let mut counters = cell.get();
        counters.misses += 1;
        counters.lookup_ms += lookup_ms;
        cell.set(counters);
    });
}

/// 現在スレッドの読み取得統計。
pub(crate) fn counters() -> ImeCounters {
    COUNTERS.with(std::cell::Cell::get)
}

/// 使用順つきの有界キャッシュ。
struct LruCache {
    limit: usize,
    clock: u64,
    entries: HashMap<String, (Option<String>, u64)>,
}

impl LruCache {
    fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            clock: 0,
            entries: HashMap::new(),
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn get(&mut self, key: &str) -> Option<Option<String>> {
        let tick = self.next_tick();
        let (value, used) = self.entries.get_mut(key)?;
        *used = tick;
        Some(value.clone())
    }

    fn insert(&mut self, key: String, value: Option<String>) {
        let tick = self.next_tick();
        if let Some((existing, used)) = self.entries.get_mut(&key) {
            *existing = value;
            *used = tick;
            return;
        }
        if self.entries.len() >= self.limit {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(key, (value, tick));
    }
}

/// 同じ文字列の読みを何度も IME へ問い合わせない。
static CACHE: LazyLock<Mutex<LruCache>> = LazyLock::new(|| Mutex::new(LruCache::new(CACHE_LIMIT)));

/// 漢字を含む文字列の読みを返す。漢字が無い・IME が使えない場合は `None`。
pub(crate) fn reading(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || !text.chars().any(is_kanji) {
        return None;
    }

    // IME 呼び出しは遅いのでロックを持ったまま実行しない。
    let cached = {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.get(text)
    };
    if let Some(cached) = cached {
        note_hit();
        return cached;
    }
    let started = Instant::now();
    let result = lookup(text).filter(|reading| !reading.trim().is_empty());
    note_miss(started.elapsed().as_secs_f64() * 1000.0);
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.insert(text.to_string(), result.clone());
    result
}

/// キャッシュにある読みだけを返す。無ければ IME を呼ばずに `None`。
///
/// ライブプレビューのように結果表示を急ぐ経路で使う。重い IME 呼び出しで
/// ワーカーを詰まらせず、確定時の `reading()` で改めて解決する。
pub(crate) fn reading_cached(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || !text.chars().any(is_kanji) {
        return None;
    }
    let cached = {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.get(text)
    };
    match cached {
        Some(value) => {
            note_hit();
            value
        }
        None => {
            note_skip();
            None
        }
    }
}

fn is_kanji(c: char) -> bool {
    matches!(c,
        '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}'
        | '\u{3005}')
}

// テストでは既定で IME を呼ばない。実 IME 検証はスレッド単位で明示的に有効化する。
#[cfg(all(test, windows))]
thread_local! {
    static REAL_IME_FOR_TESTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(all(test, windows))]
pub(crate) fn enable_real_ime_for_test() {
    REAL_IME_FOR_TESTS.with(|cell| cell.set(true));
}

#[cfg(test)]
fn lookup(_text: &str) -> Option<String> {
    #[cfg(windows)]
    {
        if REAL_IME_FOR_TESTS.with(std::cell::Cell::get) {
            return lookup_real(_text);
        }
    }
    None
}

#[cfg(not(test))]
fn lookup(text: &str) -> Option<String> {
    #[cfg(windows)]
    {
        lookup_real(text)
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        None
    }
}

#[cfg(windows)]
struct ImeClient {
    language: IFELanguage,
    _com: ComGuard,
}

#[cfg(windows)]
impl ImeClient {
    fn new() -> Option<Self> {
        unsafe {
            let com = ComGuard::init();
            // CLSID_CMultiLanguage ではなく、日本語 IME の ProgID から
            // IFELanguage を実装するクラスを作る。
            let clsid = match CLSIDFromProgID(w!("MSIME.Japan")) {
                Ok(clsid) => clsid,
                Err(exc) => {
                    crate::debug!("IME: CLSIDFromProgID に失敗: {exc:?}");
                    return None;
                }
            };
            let language: IFELanguage =
                match CoCreateInstance(&clsid, None::<&IUnknown>, CLSCTX_ALL) {
                    Ok(language) => language,
                    Err(exc) => {
                        crate::debug!("IME: CoCreateInstance に失敗: {exc:?}");
                        return None;
                    }
                };
            if let Err(exc) = language.Open() {
                crate::debug!("IME: Open に失敗: {exc:?}");
                return None;
            }
            Some(Self {
                language,
                _com: com,
            })
        }
    }

    fn phonetic(&self, text: &str) -> Option<String> {
        unsafe {
            let input = BSTR::from(text);
            let mut output = BSTR::new();
            if let Err(exc) = self.language.GetPhonetic(&input, 1, -1, &mut output) {
                crate::debug!("IME: GetPhonetic に失敗: {exc:?}");
                return None;
            }
            let reading = String::from_utf16_lossy(&output);
            if reading.is_empty() {
                None
            } else {
                Some(reading)
            }
        }
    }
}

#[cfg(windows)]
impl Drop for ImeClient {
    fn drop(&mut self) {
        unsafe {
            let _ = self.language.Close();
        }
    }
}

/// COM を初期化したときだけ `CoUninitialize` する。
#[cfg(windows)]
struct ComGuard(bool);

#[cfg(windows)]
impl ComGuard {
    fn init() -> Self {
        // 既に別の apartment で初期化済み (RPC_E_CHANGED_MODE) でも
        // そのまま IFELanguage を試す。失敗しても呼び出し側が諦める。
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self(hr.is_ok())
    }
}

#[cfg(windows)]
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// IFELanguage は STA のスレッドでしか `CoCreateInstance` できない。
///
/// UI Automation 用に MTA で初期化した監視スレッドからも読みを引けるよう、
/// 専用の STA スレッドを 1 本立ち上げて `ImeClient` を使い回す。
/// 以前は呼び出しスレッドごとに開いていたため、MTA スレッドでは常に
/// 取得に失敗し、その `None` がキャッシュへ残っていた。
#[cfg(windows)]
struct LookupWorker {
    tx: mpsc::Sender<LookupRequest>,
}

#[cfg(windows)]
struct LookupRequest {
    text: String,
    reply: mpsc::SyncSender<Option<String>>,
}

#[cfg(windows)]
static WORKER: LazyLock<Option<LookupWorker>> = LazyLock::new(spawn_lookup_worker);

#[cfg(windows)]
fn spawn_lookup_worker() -> Option<LookupWorker> {
    let (tx, rx) = mpsc::channel::<LookupRequest>();
    thread::Builder::new()
        .name("BAREVOICEJP-ime".to_string())
        .spawn(move || {
            enum State {
                Uninitialized,
                Ready(ImeClient),
                Unavailable,
            }
            let mut state = State::Uninitialized;
            for request in rx {
                if matches!(state, State::Uninitialized) {
                    state = match ImeClient::new() {
                        Some(client) => State::Ready(client),
                        None => State::Unavailable,
                    };
                }
                let result = match &state {
                    State::Ready(client) => client.phonetic(&request.text),
                    State::Unavailable | State::Uninitialized => None,
                };
                let _ = request.reply.send(result);
            }
        })
        .ok()?;
    Some(LookupWorker { tx })
}

#[cfg(windows)]
fn lookup_real(text: &str) -> Option<String> {
    let worker = WORKER.as_ref()?;
    let (reply, response) = mpsc::sync_channel(1);
    worker
        .tx
        .send(LookupRequest {
            text: text.to_string(),
            reply,
        })
        .ok()?;
    response.recv().ok().flatten()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    #[ignore = "日本語 IME (IFELanguage) が必要"]
    fn reads_kanji_with_ime() {
        enable_real_ime_for_test();
        let reading = lookup_real("漢字").expect("IME から読みを取得できません");
        assert!(!reading.is_empty(), "{reading:?}");
        assert!(!reading.chars().any(is_kanji), "{reading:?}");
        // 同じスレッドでクライアントを再利用した 2 回目も取得できる。
        let second = lookup_real("会議").expect("2 回目の読みを取得できません");
        assert!(!second.is_empty(), "{second:?}");
        assert!(!second.chars().any(is_kanji), "{second:?}");
        eprintln!("漢字 => {reading} / 会議 => {second}");
    }

    #[test]
    #[ignore = "日本語 IME (IFELanguage) が必要"]
    fn reads_kanji_from_mta_thread() {
        let (first, second) = std::thread::spawn(|| {
            unsafe {
                let _ = CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            enable_real_ime_for_test();
            (reading("構成"), reading("校正"))
        })
        .join()
        .expect("IME スレッド");
        assert!(first.is_some(), "MTA スレッドで読みを取得できない");
        assert_eq!(first, second);
    }

    #[test]
    fn ignores_kana_and_ascii() {
        assert!(reading("ひらがな").is_none());
        assert!(reading("GitHub").is_none());
    }

    #[test]
    fn lru_cache_evicts_least_recently_used_entry() {
        let mut cache = LruCache::new(2);
        cache.insert("a".to_string(), Some("A".to_string()));
        cache.insert("b".to_string(), Some("B".to_string()));
        assert_eq!(cache.get("a"), Some(Some("A".to_string())));
        cache.insert("c".to_string(), None);
        assert!(cache.get("b").is_none(), "最も古い b が残っている");
        assert_eq!(cache.get("a"), Some(Some("A".to_string())));
        assert_eq!(cache.get("c"), Some(None), "None もキャッシュ対象");
    }

    #[test]
    fn cached_only_miss_skips_lookup_and_does_not_populate() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("時刻")
            .as_nanos();
        let key = format!("漢字#{unique}");
        let before = counters();
        assert_eq!(reading_cached(&key), None);
        let after_cached = counters();
        assert_eq!(after_cached.misses - before.misses, 0);
        assert_eq!(after_cached.skipped - before.skipped, 1);

        // 省略してもキャッシュへは入れないので、通常取得では lookup が走る。
        assert_eq!(reading(&key), None);
        let after_full = counters();
        assert_eq!(after_full.misses - after_cached.misses, 1);
        assert_eq!(after_full.skipped - after_cached.skipped, 0);

        // 2 回目は None もキャッシュヒットになる。
        assert_eq!(reading(&key), None);
        let after_hit = counters();
        assert_eq!(after_hit.hits - after_full.hits, 1);
        assert_eq!(after_hit.misses - after_full.misses, 0);
    }
}
