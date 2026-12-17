//! Windows IME (IFELanguage) を使った漢字の読み取得。
//!
//! 辞書の単語だけ登録した漢字語や、認識結果に含まれる漢字の誤変換を
//! カタカナ読みへ開くために使う。IFELanguage は日本語 IME が入っている
//! Windows でのみ動く。失敗した場合は `None` を返し、呼び出し側は
//! 漢字のまま照合する。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// 同じ文字列の読みを何度も IME へ問い合わせないための上限。
const CACHE_LIMIT: usize = 2_048;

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
        return cached;
    }
    let result = lookup(text).filter(|reading| !reading.trim().is_empty());
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.insert(text.to_string(), result.clone());
    result
}

fn is_kanji(c: char) -> bool {
    matches!(c,
        '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}'
        | '\u{3005}')
}

#[cfg(windows)]
fn lookup(text: &str) -> Option<String> {
    use windows::Win32::System::Com::{
        CLSCTX_ALL, CLSIDFromProgID, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::UI::Input::Ime::IFELanguage;
    use windows::core::{BSTR, IUnknown, w};

    /// COM を初期化したときだけ `CoUninitialize` する。
    struct ComGuard(bool);
    impl ComGuard {
        fn init() -> Self {
            // 既に別の apartment で初期化済み (RPC_E_CHANGED_MODE) でも
            // そのまま IFELanguage を試す。失敗しても呼び出し側が諦める。
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            Self(hr.is_ok())
        }
    }
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    unsafe {
        let _com = ComGuard::init();
        // CLSID_CMultiLanguage ではなく、日本語 IME の ProgID から
        // IFELanguage を実装するクラスを作る。
        let clsid = match CLSIDFromProgID(w!("MSIME.Japan")) {
            Ok(clsid) => clsid,
            Err(exc) => {
                crate::debug!("IME: CLSIDFromProgID に失敗: {exc:?}");
                return None;
            }
        };
        let language: IFELanguage = match CoCreateInstance(&clsid, None::<&IUnknown>, CLSCTX_ALL) {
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

        let input = BSTR::from(text);
        let mut output = BSTR::new();
        let result = language.GetPhonetic(&input, 1, -1, &mut output);
        let _ = language.Close();
        if let Err(exc) = result {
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

#[cfg(not(windows))]
fn lookup(_text: &str) -> Option<String> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    #[ignore = "日本語 IME (IFELanguage) が必要"]
    fn reads_kanji_with_ime() {
        let reading = reading("漢字").expect("IME から読みを取得できません");
        assert!(!reading.is_empty(), "{reading:?}");
        assert!(!reading.chars().any(is_kanji), "{reading:?}");
        eprintln!("漢字 => {reading}");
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
}
