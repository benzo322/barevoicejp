//! 貼り付け後の修正から自動登録する置換辞書。
//!
//! 入力欄の全文は差分計算にだけ使い、計算後は保持しない。保存・ログ出力の
//! 対象は、変更された最小範囲（誤変換と修正後）と観測回数だけ。誤変換か
//! どうかは読み（漢字は Windows IME、かなは正規化した読み）が一致するかで
//! 判定し、単なる言い換えを学習しない。
//!
//! 手動辞書 (`replacements.json`) とは別ファイルで管理し、整形時は手動辞書を
//! 優先する。同じ修正を 2 回検知したら自動登録し、ユーザーが削除したペアは
//! ブロックして再学習しない。

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::text::WordEntry;

/// 自動登録までに必要な検知回数。
pub(crate) const PROMOTE_COUNT: u32 = 2;

/// 1 つのペアの最大文字数。長文の書き直しを辞書へ入れない。
const MAX_PAIR_CHARS: usize = 32;
/// 保留中・自動登録済みのペアの上限。
const MAX_PENDING: usize = 100;
const MAX_ENTRIES: usize = 200;
/// ブロック済みペアの上限。
const MAX_BLOCKED: usize = 200;
/// 読みが短すぎる誤変換 (1 文字など) を学習しない下限。
const MIN_READING_CHARS: usize = 2;
/// 編集後の入力欄テキストが落ち着くまで待つ時間。
pub(crate) const STABILIZE_DELAY: Duration = Duration::from_millis(220);

/// 誤変換 → 修正後 の 1 ペア。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AutoPair {
    pub(crate) from: String,
    pub(crate) to: String,
}

#[cfg(test)]
impl AutoPair {
    pub(crate) fn new(from: &str, to: &str) -> Option<Self> {
        sanitize_pair(from, to)
    }
}

/// 1 回だけ検知した保留ペア。2 回目で自動登録へ昇格する。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingEntry {
    pub(crate) from: String,
    pub(crate) to: String,
    #[serde(default = "initial_count")]
    pub(crate) count: u32,
}

fn initial_count() -> u32 {
    1
}

/// 検知結果。保存が必要かどうかは [`ObserveOutcome::changed`] で判定する。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ObserveOutcome {
    /// 保留として記録した。
    Recorded,
    /// 2 回目の検知で自動辞書へ登録した。
    Promoted,
    /// 既に自動登録済み。
    Already,
    /// ユーザーが削除したペアのため無視した。
    Blocked,
    /// 手動辞書に同じキーがあるため学習しない。
    IgnoredManual,
    /// 同じ誤変換に対して別の修正が提案されており、競合として無視した。
    Conflict,
    /// ペアとして不正、または上限に達した。
    Invalid,
}

impl ObserveOutcome {
    pub(crate) fn changed(self) -> bool {
        matches!(self, Self::Recorded | Self::Promoted)
    }
}

pub(crate) fn sanitize_pair(from: &str, to: &str) -> Option<AutoPair> {
    let from = from.trim();
    let to = to.trim();
    if from.is_empty() || to.is_empty() || from == to {
        return None;
    }
    if from.chars().count() > MAX_PAIR_CHARS || to.chars().count() > MAX_PAIR_CHARS {
        return None;
    }
    if from
        .chars()
        .chain(to.chars())
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    Some(AutoPair {
        from: from.to_string(),
        to: to.to_string(),
    })
}

/// 入力欄の全文を保持しない自動辞書の状態。
#[derive(Clone, Debug, Default)]
pub(crate) struct AutoDictionary {
    entries: Vec<AutoPair>,
    pending: Vec<PendingEntry>,
    blocked: Vec<AutoPair>,
}

impl AutoDictionary {
    /// 保存ファイルから復元した部品を検証・正規化して構築する。
    pub(crate) fn from_parts(
        entries: Vec<AutoPair>,
        pending: Vec<PendingEntry>,
        blocked: Vec<AutoPair>,
    ) -> Self {
        sanitize_parts(entries, pending, blocked)
    }

    /// 自動登録済みのエントリ (UI 表示用、登録順)。
    pub(crate) fn entries(&self) -> Vec<AutoPair> {
        self.entries.clone()
    }

    /// 永続化用の保留ペア。
    pub(crate) fn pending_snapshot(&self) -> Vec<PendingEntry> {
        self.pending.clone()
    }

    /// 設定画面へ表示する保留ペア (登録順)。
    pub(crate) fn pending_pairs(&self) -> Vec<AutoPair> {
        self.pending
            .iter()
            .map(|entry| AutoPair {
                from: entry.from.clone(),
                to: entry.to.clone(),
            })
            .collect()
    }

    /// 永続化用のブロック済みペア。
    pub(crate) fn blocked_snapshot(&self) -> Vec<AutoPair> {
        self.blocked.clone()
    }

    /// 整形器へ渡す置換ペア。
    pub(crate) fn replacements(&self) -> Vec<(String, String)> {
        self.entries
            .iter()
            .map(|pair| (pair.from.clone(), pair.to.clone()))
            .collect()
    }

    /// 1 回の修正検知を記録する。`manual_keys` に同じキーがあれば手動辞書を
    /// 優先して学習しない。
    pub(crate) fn observe(
        &mut self,
        from: &str,
        to: &str,
        manual_keys: &HashSet<String>,
    ) -> ObserveOutcome {
        let Some(pair) = sanitize_pair(from, to) else {
            return ObserveOutcome::Invalid;
        };
        if self.blocked.contains(&pair) {
            return ObserveOutcome::Blocked;
        }
        if manual_keys.contains(&pair.from) {
            return ObserveOutcome::IgnoredManual;
        }
        if self.entries.contains(&pair) {
            return ObserveOutcome::Already;
        }
        if self.entries.iter().any(|entry| entry.from == pair.from)
            || self
                .pending
                .iter()
                .any(|entry| entry.from == pair.from && entry.to != pair.to)
        {
            return ObserveOutcome::Conflict;
        }
        if let Some(index) = self
            .pending
            .iter()
            .position(|entry| entry.from == pair.from && entry.to == pair.to)
        {
            if self.pending[index].count.saturating_add(1) >= PROMOTE_COUNT {
                if self.entries.len() >= MAX_ENTRIES {
                    return ObserveOutcome::Invalid;
                }
                self.pending.remove(index);
                self.entries.push(pair);
                return ObserveOutcome::Promoted;
            }
            self.pending[index].count = self.pending[index]
                .count
                .saturating_add(1)
                .min(PROMOTE_COUNT - 1);
            return ObserveOutcome::Recorded;
        }
        if self.pending.len() >= MAX_PENDING || self.entries.len() >= MAX_ENTRIES {
            return ObserveOutcome::Invalid;
        }
        self.pending.push(PendingEntry {
            from: pair.from,
            to: pair.to,
            count: 1,
        });
        ObserveOutcome::Recorded
    }

    /// 自動登録エントリを削除し、同じペアをブロックリストへ入れる。
    ///
    /// ブロックしたペアは以降 [`AutoDictionary::observe`] で無視される。
    pub(crate) fn remove(&mut self, from: &str, to: &str) -> bool {
        let Some(pair) = sanitize_pair(from, to) else {
            return false;
        };
        let entries_before = self.entries.len();
        self.entries.retain(|entry| entry != &pair);
        let pending_before = self.pending.len();
        self.pending
            .retain(|entry| !(entry.from == pair.from && entry.to == pair.to));
        let removed = self.entries.len() != entries_before || self.pending.len() != pending_before;
        if removed && !self.blocked.contains(&pair) {
            if self.blocked.len() >= MAX_BLOCKED {
                self.blocked.remove(0);
            }
            self.blocked.push(pair);
        }
        removed
    }
}

fn sanitize_parts(
    entries: Vec<AutoPair>,
    pending_entries: Vec<PendingEntry>,
    blocked: Vec<AutoPair>,
) -> AutoDictionary {
    let mut seen_blocked = HashSet::new();
    let blocked: Vec<AutoPair> = blocked
        .into_iter()
        .filter_map(|pair| sanitize_pair(&pair.from, &pair.to))
        .filter(|pair| seen_blocked.insert((pair.from.clone(), pair.to.clone())))
        .take(MAX_BLOCKED)
        .collect();

    let mut seen_entries = HashSet::new();
    let mut seen_from = HashSet::new();
    let mut cleaned_entries: Vec<AutoPair> = Vec::new();
    for pair in entries {
        let Some(pair) = sanitize_pair(&pair.from, &pair.to) else {
            continue;
        };
        if seen_blocked.contains(&(pair.from.clone(), pair.to.clone()))
            || !seen_entries.insert((pair.from.clone(), pair.to.clone()))
            || !seen_from.insert(pair.from.clone())
        {
            continue;
        }
        if cleaned_entries.len() >= MAX_ENTRIES {
            break;
        }
        cleaned_entries.push(pair);
    }

    let mut pending: Vec<PendingEntry> = Vec::new();
    let mut seen_pending = HashSet::new();
    for entry in pending_entries {
        let Some(pair) = sanitize_pair(&entry.from, &entry.to) else {
            continue;
        };
        if seen_blocked.contains(&(pair.from.clone(), pair.to.clone()))
            || !seen_pending.insert((pair.from.clone(), pair.to.clone()))
            || cleaned_entries
                .iter()
                .any(|active| active.from == pair.from)
            || pending.iter().any(|active| active.from == pair.from)
        {
            continue;
        }
        if entry.count >= PROMOTE_COUNT {
            if cleaned_entries.len() < MAX_ENTRIES
                && !cleaned_entries
                    .iter()
                    .any(|active| active.from == pair.from)
            {
                seen_entries.insert((pair.from.clone(), pair.to.clone()));
                seen_from.insert(pair.from.clone());
                cleaned_entries.push(pair);
            }
            continue;
        }
        if pending.len() >= MAX_PENDING {
            break;
        }
        pending.push(PendingEntry {
            from: pair.from,
            to: pair.to,
            count: entry.count.clamp(1, PROMOTE_COUNT.saturating_sub(1).max(1)),
        });
    }

    AutoDictionary {
        entries: cleaned_entries,
        pending,
        blocked,
    }
}

/// 手動辞書・単語辞書に含まれるキー。自動辞書の学習対象から外す。
pub(crate) fn manual_keys(
    replacements: &[(String, String)],
    words: &[WordEntry],
) -> HashSet<String> {
    let mut keys = HashSet::new();
    for (key, _) in replacements {
        let key = key.trim();
        if !key.is_empty() {
            keys.insert(key.to_string());
        }
    }
    for word in words {
        let target = word.target().trim();
        if !target.is_empty() {
            keys.insert(target.to_string());
        }
        if let Some(reading) = word.reading() {
            let reading = reading.trim();
            if !reading.is_empty() {
                keys.insert(reading.to_string());
            }
        }
    }
    keys
}

/// 自動辞書を先、手動辞書を後に並べて整形器へ渡す。
///
/// `TextFormatter` は同じキーを後から来た値で上書きするため、手動辞書が
/// 必ず自動辞書より優先される。手動辞書 (置換・単語) と同じキーの自動
/// エントリは渡す前に落とし、単語辞書の恒等置換が自動辞書に負けないように
/// する。
pub(crate) fn merge_replacements(
    auto: &[(String, String)],
    manual: &[(String, String)],
    words: &[WordEntry],
) -> Vec<(String, String)> {
    let manual_keys = manual_keys(manual, words);
    let mut merged = Vec::with_capacity(auto.len() + manual.len());
    for (key, value) in auto {
        if manual_keys.contains(key.trim()) {
            continue;
        }
        merged.push((key.clone(), value.clone()));
    }
    merged.extend(manual.iter().cloned());
    merged
}

/// 入力欄を変更前後のテキストから、貼り付け範囲内の最小変更を抽出する。
///
/// `baseline` は貼り付け直後の入力欄全体、`edited` はユーザー編集後、
/// `pasted` は貼り付けたテキスト。変更が貼り付け範囲の外や、単なる挿入・
/// 削除だけの場合は `None` を返す。
pub(crate) fn extract_correction(baseline: &str, edited: &str, pasted: &str) -> Option<AutoPair> {
    if baseline == edited || pasted.is_empty() {
        return None;
    }
    let baseline_chars: Vec<char> = baseline.chars().collect();
    let edited_chars: Vec<char> = edited.chars().collect();
    let prefix = baseline_chars
        .iter()
        .zip(edited_chars.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let max_suffix = baseline_chars
        .len()
        .min(edited_chars.len())
        .saturating_sub(prefix);
    let suffix = baseline_chars
        .iter()
        .rev()
        .zip(edited_chars.iter().rev())
        .take(max_suffix)
        .take_while(|(left, right)| left == right)
        .count();
    let old_end = baseline_chars.len() - suffix;
    let new_end = edited_chars.len() - suffix;
    if prefix >= old_end || prefix >= new_end {
        return None;
    }
    let pasted_chars: Vec<char> = pasted.chars().collect();
    if pasted_chars.is_empty() || pasted_chars.len() > baseline_chars.len() {
        return None;
    }
    let inside_pasted = (0..=baseline_chars.len() - pasted_chars.len())
        .filter(|&start| baseline_chars[start..start + pasted_chars.len()] == pasted_chars[..])
        .any(|start| prefix >= start && old_end <= start + pasted_chars.len());
    if !inside_pasted {
        return None;
    }
    let old_span: String = baseline_chars[prefix..old_end].iter().collect();
    let new_span: String = edited_chars[prefix..new_end].iter().collect();
    sanitize_pair(&old_span, &new_span)
}

fn is_kanji(c: char) -> bool {
    matches!(c,
        '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}'
        | '\u{3005}')
}

fn is_kana(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{30ff}'
        | '\u{31f0}'..='\u{31ff}'
        | '\u{ff66}'..='\u{ff9f}')
}

fn normalize_kana_char(c: char) -> char {
    match c {
        '\u{3041}'..='\u{3096}' => char::from_u32(c as u32 + 0x60).unwrap_or(c),
        '\u{309d}' => '\u{30fd}',
        '\u{309e}' => '\u{30fe}',
        _ => c,
    }
}

fn fold_kana(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .map(normalize_kana_char)
        .collect()
}

fn reading_key<F>(text: &str, lookup: &F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let has_kanji = text.chars().any(is_kanji);
    let raw = if has_kanji {
        lookup(text)?
    } else if text.chars().all(is_kana) {
        text.to_string()
    } else {
        // 英数字だけ・かなと英字の混在は IME の読みで誤変換を確認できない。
        return None;
    };
    let key = fold_kana(&raw);
    if key.chars().count() < MIN_READING_CHARS || key.chars().any(is_kanji) {
        return None;
    }
    Some(key)
}

/// 修正が「誤変換の修正」かどうか。前後の読みが一致しない言い換えは弾く。
pub(crate) fn is_misconversion<F>(pair: &AutoPair, lookup: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let Some(left) = reading_key(&pair.from, &lookup) else {
        return false;
    };
    let Some(right) = reading_key(&pair.to, &lookup) else {
        return false;
    };
    left == right
}

/// 入力欄の状態を追跡し、安定した編集から修正ペアを 1 つ取り出す。
///
/// `baseline` / `pending` に保持する入力欄テキストはインメモリの一時状態で、
/// 確定・破棄時に即座に消す。ログ・ファイルへは書き出さない。
pub(crate) struct CorrectionSession {
    pasted: String,
    baseline: Option<String>,
    pending: Option<PendingText>,
    finished: bool,
}

struct PendingText {
    text: String,
    since: Instant,
}

/// [`CorrectionSession::feed`] の結果。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SessionStep {
    /// まだ貼り付け後のベースライン待ち、または編集なし。
    Waiting,
    /// 編集を検知したが、テキストが落ち着くのを待っている。
    Pending,
    /// 編集が確定した。`Some` なら抽出したペア (読みの検証は呼び出し側)。
    Finished(Option<AutoPair>),
}

impl CorrectionSession {
    pub(crate) fn new(pasted: impl Into<String>) -> Self {
        Self {
            pasted: pasted.into(),
            baseline: None,
            pending: None,
            finished: false,
        }
    }

    pub(crate) fn has_baseline(&self) -> bool {
        self.baseline.is_some()
    }

    /// 現在の入力欄テキストを渡す。テキストの所有権は受け取り、確定・破棄まで
    /// 必要な最小限だけを保持する。
    pub(crate) fn feed(&mut self, text: String, now: Instant) -> SessionStep {
        if self.finished {
            return SessionStep::Finished(None);
        }
        if self.baseline.is_none() {
            if !self.pasted.is_empty() && text.contains(self.pasted.as_str()) {
                self.baseline = Some(text);
            }
            // `text` はここで破棄される (ベースラインに採用しなかった場合)。
            return SessionStep::Waiting;
        }

        let baseline = self.baseline.as_deref().unwrap_or_default();
        if text == baseline {
            self.pending = None;
            return SessionStep::Waiting;
        }
        let stable = self.pending.as_ref().is_some_and(|pending| {
            pending.text == text && now.saturating_duration_since(pending.since) >= STABILIZE_DELAY
        });
        if stable {
            let candidate = extract_correction(baseline, &text, &self.pasted);
            self.clear();
            self.finished = true;
            return SessionStep::Finished(candidate);
        }
        let same_pending = self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.text == text);
        if !same_pending {
            self.pending = Some(PendingText { text, since: now });
        }
        SessionStep::Pending
    }

    /// 保持中の入力欄テキストを即座に破棄する。
    pub(crate) fn clear(&mut self) {
        self.baseline = None;
        self.pending = None;
        self.pasted.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("時刻")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "barevoicejp-auto-dict-{name}-{}-{unique}.json",
            std::process::id()
        ))
    }

    fn lookup(entries: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    #[test]
    fn extracts_minimal_correction_inside_pasted_text() {
        let pair = extract_correction(
            "前置き今日は雨です後置き",
            "前置き今日は飴です後置き",
            "今日は雨です",
        )
        .expect("修正を抽出できない");
        assert_eq!(pair.from, "雨");
        assert_eq!(pair.to, "飴");

        let pair = extract_correction("今日は雨です", "今日は雪です", "今日は雨です")
            .expect("修正を抽出できない");
        assert_eq!(pair.from, "雨");
        assert_eq!(pair.to, "雪");
    }

    #[test]
    fn rejects_changes_outside_pasted_text_or_pure_edits() {
        // 貼り付け範囲の外だけの変更。
        assert_eq!(
            extract_correction("前今日は雨", "後今日は雨", "今日は雨"),
            None
        );
        // 挿入だけ・削除だけ。
        assert_eq!(
            extract_correction("今日は雨", "今日は雨です", "今日は雨"),
            None
        );
        assert_eq!(
            extract_correction("今日は雨です", "今日は雨", "今日は雨です"),
            None
        );
        // 変更なし。
        assert_eq!(extract_correction("今日は雨", "今日は雨", "今日は雨"), None);
        // 貼り付けたテキストが含まれない。
        assert_eq!(extract_correction("別の文", "別の語", "今日は雨"), None);
    }

    #[test]
    fn rejects_long_or_control_character_pairs() {
        let long = "あ".repeat(MAX_PAIR_CHARS + 1);
        assert_eq!(sanitize_pair(&long, "い"), None);
        assert_eq!(sanitize_pair("誤\n変換", "正解"), None);
        assert_eq!(sanitize_pair("同じ", "同じ"), None);
    }

    #[test]
    fn misconversion_requires_matching_readings() {
        let lookup = lookup(&[
            ("構成", "コウセイ"),
            ("校正", "コウセイ"),
            ("今日", "キョウ"),
            ("本日", "ホンニチ"),
        ]);
        let homophone = AutoPair::new("構成", "校正").expect("ペア");
        assert!(is_misconversion(&homophone, &lookup));
        let kana_to_kanji = AutoPair::new("きょう", "今日").expect("ペア");
        assert!(is_misconversion(&kana_to_kanji, &lookup));
        let paraphrase = AutoPair::new("今日", "本日").expect("ペア");
        assert!(!is_misconversion(&paraphrase, &lookup));
        // 読みが取得できない・英字だけは学習しない。
        assert!(!is_misconversion(
            &AutoPair::new("構成", "構成2").expect("ペア"),
            &lookup
        ));
        assert!(!is_misconversion(
            &AutoPair::new("Github", "GitHub").expect("ペア"),
            &lookup
        ));
    }

    #[test]
    fn promotes_on_second_observation_and_persists() {
        let path = temp_path("promote");
        let mut dictionary = crate::auto_store::load(&path);
        let manual = HashSet::new();
        assert_eq!(
            dictionary.observe("構成", "校正", &manual),
            ObserveOutcome::Recorded
        );
        assert!(dictionary.entries().is_empty());
        // 再読み込みしても保留回数が残る。
        crate::auto_store::save(&path, &dictionary).expect("保存");
        let mut dictionary = crate::auto_store::load(&path);
        assert_eq!(
            dictionary.observe("構成", "校正", &manual),
            ObserveOutcome::Promoted
        );
        crate::auto_store::save(&path, &dictionary).expect("保存");
        let loaded = crate::auto_store::load(&path);
        assert_eq!(loaded.entries().len(), 1);
        assert_eq!(loaded.entries()[0].from, "構成");
        assert_eq!(loaded.entries()[0].to, "校正");
        assert_eq!(
            loaded.replacements(),
            vec![("構成".to_string(), "校正".to_string())]
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn pending_pairs_shows_only_unpromoted_entries() {
        let mut dictionary = AutoDictionary::default();
        let manual = HashSet::new();
        dictionary.observe("構成", "校正", &manual);
        assert_eq!(
            dictionary.pending_pairs(),
            vec![AutoPair {
                from: "構成".to_string(),
                to: "校正".to_string(),
            }]
        );
        dictionary.observe("構成", "校正", &manual);
        assert!(dictionary.pending_pairs().is_empty());
    }

    #[test]
    fn delete_blocks_pair_from_relearning() {
        let mut dictionary = AutoDictionary::default();
        let manual = HashSet::new();
        for _ in 0..PROMOTE_COUNT {
            dictionary.observe("構成", "校正", &manual);
        }
        assert_eq!(dictionary.entries().len(), 1);
        assert!(dictionary.remove("構成", "校正"));
        assert!(dictionary.entries().is_empty());
        assert!(!dictionary.remove("構成", "校正"));
        assert_eq!(
            dictionary.observe("構成", "校正", &manual),
            ObserveOutcome::Blocked
        );
        assert!(dictionary.entries().is_empty());
    }

    #[test]
    fn manual_dictionary_is_not_duplicated_and_wins_priority() {
        let mut dictionary = AutoDictionary::default();
        let manual_keys = HashSet::from(["構成".to_string()]);
        assert_eq!(
            dictionary.observe("構成", "校正", &manual_keys),
            ObserveOutcome::IgnoredManual
        );
        assert!(dictionary.entries().is_empty());

        let auto = vec![("構成".to_string(), "校正".to_string())];
        let manual = vec![("構成".to_string(), "手動".to_string())];
        let merged = merge_replacements(&auto, &manual, &[]);
        // 手動辞書と衝突する自動エントリは渡す前に落とす。
        assert_eq!(merged, vec![("構成".to_string(), "手動".to_string())]);
        let formatter = crate::text::TextFormatter::new(&merged, &[], 80.0, true, true, true);
        assert_eq!(formatter.format("構成を確認"), "手動を確認");

        // 単語辞書だけに同じ語がある場合も、自動辞書に上書きされない。
        let words = vec![crate::text::WordEntry::from_parts("構成".to_string(), None)];
        let merged = merge_replacements(&auto, &[], &words);
        assert!(merged.is_empty());
        let formatter = crate::text::TextFormatter::new(&merged, &words, 80.0, true, true, true);
        assert_eq!(formatter.format("構成を確認"), "構成を確認");
    }

    #[test]
    fn conflicting_target_for_same_source_is_ignored() {
        let mut dictionary = AutoDictionary::default();
        let manual = HashSet::new();
        assert_eq!(
            dictionary.observe("構成", "校正", &manual),
            ObserveOutcome::Recorded
        );
        assert_eq!(
            dictionary.observe("構成", "構造", &manual),
            ObserveOutcome::Conflict
        );
    }

    #[test]
    fn extraction_keeps_surrounding_input_text_out_of_stored_pair() {
        let path = temp_path("privacy");
        let now = Instant::now();
        let mut session = CorrectionSession::new("今日は雨です");
        session.feed("前置き今日は雨です".to_string(), now);
        session.feed(
            "前置き今日は飴です".to_string(),
            now + Duration::from_millis(50),
        );
        let SessionStep::Finished(Some(pair)) = session.feed(
            "前置き今日は飴です".to_string(),
            now + Duration::from_millis(50) + STABILIZE_DELAY,
        ) else {
            panic!("修正を抽出できない");
        };
        assert_eq!(pair.from, "雨");
        assert_eq!(pair.to, "飴");

        let mut dictionary = AutoDictionary::default();
        let manual = HashSet::new();
        for _ in 0..PROMOTE_COUNT {
            dictionary.observe(&pair.from, &pair.to, &manual);
        }
        crate::auto_store::save(&path, &dictionary).expect("保存");
        let saved = fs::read_to_string(&path).expect("読み込み");
        assert!(saved.contains("雨"));
        assert!(saved.contains("飴"));
        assert!(!saved.contains("今日は"));
        assert!(!saved.contains("前置き"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn session_waits_for_baseline_then_requires_stable_edit() {
        let now = Instant::now();
        let mut session = CorrectionSession::new("今日は雨です");
        assert_eq!(
            session.feed("貼り付け前".to_string(), now),
            SessionStep::Waiting
        );
        assert!(!session.has_baseline());
        assert_eq!(
            session.feed(
                "前置き今日は雨です".to_string(),
                now + Duration::from_millis(100)
            ),
            SessionStep::Waiting
        );
        assert!(session.has_baseline());

        // 編集直後は待ち。
        assert_eq!(
            session.feed(
                "前置き今日は飴です".to_string(),
                now + Duration::from_millis(200)
            ),
            SessionStep::Pending
        );
        // 安定する前は確定しない。
        assert_eq!(
            session.feed(
                "前置き今日は飴です".to_string(),
                now + Duration::from_millis(300)
            ),
            SessionStep::Pending
        );
        // 別の編集に差し替わったらその時刻から数え直す。
        assert_eq!(
            session.feed(
                "前置き今日は雪です".to_string(),
                now + Duration::from_millis(350)
            ),
            SessionStep::Pending
        );
        let step = session.feed(
            "前置き今日は雪です".to_string(),
            now + Duration::from_millis(350) + STABILIZE_DELAY,
        );
        let SessionStep::Finished(Some(pair)) = step else {
            panic!("編集が確定しない: {step:?}");
        };
        assert_eq!(pair.from, "雨");
        assert_eq!(pair.to, "雪");
        // 確定後は入力欄テキストを保持しない。
        assert!(!session.has_baseline());
        assert_eq!(
            session.feed("どんな内容".to_string(), now + Duration::from_secs(1)),
            SessionStep::Finished(None)
        );
    }

    #[test]
    fn session_undo_returns_to_waiting_without_candidate() {
        let now = Instant::now();
        let mut session = CorrectionSession::new("今日は雨");
        session.feed("今日は雨".to_string(), now);
        assert_eq!(
            session.feed("今日は雨".to_string(), now + Duration::from_millis(100)),
            SessionStep::Waiting
        );
        assert_eq!(
            session.feed("今日は雪".to_string(), now + Duration::from_millis(200)),
            SessionStep::Pending
        );
        // 元に戻したら保留を破棄して待機へ戻る。
        assert_eq!(
            session.feed("今日は雨".to_string(), now + Duration::from_millis(300)),
            SessionStep::Waiting
        );
        assert_eq!(
            session.feed("今日は雪".to_string(), now + Duration::from_millis(400)),
            SessionStep::Pending
        );
        assert!(matches!(
            session.feed(
                "今日は雪".to_string(),
                now + Duration::from_millis(400) + STABILIZE_DELAY
            ),
            SessionStep::Finished(Some(_))
        ));
    }

    #[test]
    #[ignore = "日本語 IME (IFELanguage) が必要"]
    fn real_ime_guard_accepts_homophone_and_rejects_paraphrase() {
        crate::ime::enable_real_ime_for_test();
        let lookup = crate::ime::reading;
        let homophone = AutoPair::new("構成", "校正").expect("ペア");
        assert!(is_misconversion(&homophone, lookup));
        let kana_to_kanji = AutoPair::new("きょう", "今日").expect("ペア");
        assert!(is_misconversion(&kana_to_kanji, lookup));
        let paraphrase = AutoPair::new("今日", "本日").expect("ペア");
        assert!(!is_misconversion(&paraphrase, lookup));
    }

    #[test]
    fn manual_keys_include_replacements_and_words() {
        let words = vec![crate::text::WordEntry::from_parts(
            "GitHub".to_string(),
            Some("ギットハブ".to_string()),
        )];
        let replacements = vec![("構成".to_string(), "校正".to_string())];
        let keys = manual_keys(&replacements, &words);
        assert!(keys.contains("構成"));
        assert!(keys.contains("GitHub"));
        assert!(keys.contains("ギットハブ"));
    }
}
