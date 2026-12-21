//! テキスト整形と辞書ファイル。
//!
//! 旧 Python 実装の `TextFormatter` / `load_words` /
//! `load_external_replacements` を移植。タグ除去、空白正規化、
//! replacements.json の完全一致置換、words.txt のファジー置換、
//! 英日境界のスペース補正を同じ順序で適用する。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use crate::config::{
    FUZZY_LENGTH_SLACK, FUZZY_LENIENT_MIN_CHARS, FUZZY_LENIENT_THRESHOLD, FUZZY_MIN_CHARS,
};

/// 辞書ファイルの置き場所 (カレントディレクトリ基準)。
pub(crate) const REPLACEMENTS_PATH: &str = "replacements.json";
pub(crate) const HOTWORDS_PATH: &str = "hotwords.txt";
pub(crate) const WORDS_PATH: &str = "words.txt";
const HOTWORDS_TEMPLATE: &str = "GitHub Actions\nDocker\nAPI\n";
const WORDS_TEMPLATE: &str = "\
# 1行に1語。読みは書かなくてもよい (英語は自動で推定する)。
# 読みを固定したい場合だけ「正式表記 : 読み」と書く。
GitHub Actions
GitHub
Docker
Kubernetes
API
PR
DB
";

/// 完全一致キーを境界判定する最小長。
///
/// これ未満 (2〜3 文字) の短い読みは、同種の仮名が連続する語の一部に
/// だけ現れる場合に一致させない (例: 「モニター」の「ター」)。助詞が
/// 続く場合は語の切れ目として扱う (例: 「ろぐを」「すどで」)。
/// 4 文字以上は語として十分に特定的なので、複合語
/// (「ドッカーコンテナ」) を壊さないよう部分一致を許す。
const EXACT_BOUNDARY_MIN_CHARS: usize = FUZZY_MIN_CHARS;

/// 自動生成した読みを受け入れる最低類似度 (%)。
///
/// 手入力の読みより表記揺れが大きいため、長い読みでも緩めすぎない。
const FUZZY_GENERATED_THRESHOLD: f64 = 78.0;

/// 読みが短い項目の最低類似度 (%)。
///
/// 4〜5 文字の読みは普通のカタカナ語と部分一致しやすい。1 文字違いを
/// 救う 85% を下限にして、無関係な語への置換を抑える。
const FUZZY_SHORT_THRESHOLD: f64 = 85.0;

const PARTICLES: [char; 9] = ['で', 'に', 'を', 'は', 'が', 'の', 'と', 'へ', 'も'];

/// 助詞か。
fn is_particle(c: char) -> bool {
    PARTICLES.contains(&c)
}

/// 辞書のファジー一致で書き換えない普通の日本語。
///
/// 製品名に似ているだけの一般語 (コンピューター→Composer など) を
/// 守る。完全一致の置換はこの制限を受けない。
const COMMON_JA_WORDS: &[&str] = &[
    "モニター",
    "コンピューター",
    "コンピュータ",
    "センター",
    "パラメーター",
    "コアラ",
    "シームレス",
    "リバースプロキシ",
    "オークション",
    "サステナブル",
    "ペガサス",
    "ソックス",
    "ランチ",
    "テスト",
    "ログ",
    "クラスタ",
    "サーバー",
    "サーバ",
    "データ",
    "メモリ",
    "バグ",
    "コード",
    "ファイル",
    "フォルダ",
    "ユーザー",
    "プロセス",
    "スレッド",
    "ネットワーク",
    "データベース",
    "アプリ",
    "システム",
    "プログラム",
    "ツール",
    "ページ",
    "サイト",
    "サービス",
    "クラウド",
    "セキュリティ",
    "エラー",
    "ログイン",
    "パスワード",
    "メール",
    "チャット",
    "モデル",
    "トークン",
    "プロンプト",
    "バージョン",
    "アップデート",
    "インストール",
    "ダウンロード",
    "アップロード",
    "バックアップ",
    "リスト",
    "グループ",
    "メンバー",
    "チーム",
    "プロジェクト",
    "タスク",
    "スケジュール",
    "レビュー",
    "コメント",
    "メッセージ",
    "ニュース",
    "レポート",
    "ドキュメント",
    "サンプル",
];

fn is_common_ja_word(chars: &[char]) -> bool {
    let text: String = chars.iter().collect();
    COMMON_JA_WORDS.contains(&text.as_str())
}

/// words.txt の 1 行分。
///
/// コロン無しの英字は `reading = None` (読みを自動生成)、
/// 日本語は語自体を読みとして扱う。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WordEntry {
    target: String,
    reading: Option<String>,
}

impl WordEntry {
    pub(crate) fn target(&self) -> &str {
        &self.target
    }

    pub(crate) fn reading(&self) -> Option<&str> {
        self.reading.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn from_parts(target: String, reading: Option<String>) -> Self {
        Self { target, reading }
    }
}

/// 日本語 (かな・漢字・々) かどうか。英日境界の空白補正に使う。
fn is_ja_char(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{30ff}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{3005}'
        | '\u{3006}')
}

/// 漢字 (CJK 統合漢字・々) かどうか。
fn is_kanji_char(c: char) -> bool {
    matches!(c,
        '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}'
        | '\u{3005}')
}

fn is_ascii_alpha(c: char) -> bool {
    c.is_ascii_alphabetic()
}

/// ひらがな・カタカナ・長音。ファジー一致のコア判定に使う。
fn kana_script(c: char) -> Option<u8> {
    match c {
        '\u{3041}'..='\u{3096}' => Some(1),
        '\u{30a1}'..='\u{30fa}' | '\u{30fc}' | '\u{31f0}'..='\u{31ff}' => Some(2),
        _ => None,
    }
}

/// コアが仮名だけで構成され、外側と文字種が連続していないか。
///
/// 漢字や英字を巻き込んだ一致 (例: 「ドッカーで起」) や、
/// 長いカタカナ語の途中だけに一致する (例: 「プロジェクト」の「ジェクト」)
/// ことを防ぐ。
fn is_fuzzy_core_boundary(text: &[char], start: usize, end: usize) -> bool {
    if start >= end || !text[start..end].iter().all(|&c| kana_script(c).is_some()) {
        return false;
    }
    let first_script = kana_script(text[start]);
    let last_script = kana_script(text[end - 1]);
    // 長い読みは複合語の一部でも置換する (「ギッタハブアクションズ」+
    // 「ドッカー連携」)。短い読みだけ語の切れ目を要求する。
    let long = end - start >= FUZZY_LENIENT_MIN_CHARS;
    if start > 0 {
        let left_script = kana_script(text[start - 1]);
        if !long && left_script.is_some() && left_script == first_script {
            return false;
        }
    }
    if end < text.len() {
        let right_script = kana_script(text[end]);
        if !long && right_script.is_some() && right_script == last_script {
            return false;
        }
    }
    true
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

/// UTF-8 (BOM 許容) でファイルを読む。読めなければ `None`。
fn read_utf8_bom(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let text = match bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        Some(rest) => String::from_utf8_lossy(rest).into_owned(),
        None => String::from_utf8_lossy(&bytes).into_owned(),
    };
    Some(text)
}

/// ファイルの更新時刻。存在しない・取得できない場合は `None`。
pub(crate) fn file_mtime_ns(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

// ---------------------------------------------------------------------------
// 辞書ファイル
// ---------------------------------------------------------------------------
/// hotwords.txt が無ければサンプルを生成する。
pub(crate) fn ensure_hotwords_file(path: &Path) {
    if path.exists() {
        return;
    }
    match fs::write(path, HOTWORDS_TEMPLATE) {
        Ok(()) => crate::info!("ホットワードテンプレートを生成しました: {}", path.display()),
        Err(exc) => crate::warn!(
            "ホットワードテンプレートを生成できません: {} ({exc})",
            path.display()
        ),
    }
}

/// words.txt が無ければサンプルを生成する。
pub(crate) fn ensure_words_file(path: &Path) {
    if path.exists() {
        return;
    }
    match fs::write(path, WORDS_TEMPLATE) {
        Ok(()) => crate::info!("単語辞書テンプレートを生成しました: {}", path.display()),
        Err(exc) => crate::warn!(
            "単語辞書テンプレートを生成できません: {} ({exc})",
            path.display()
        ),
    }
}

/// hotwords.txt の空行を除いた行数。
pub(crate) fn count_hotwords(path: &Path) -> usize {
    let Some(text) = read_utf8_bom(path) else {
        return 0;
    };
    text.lines().filter(|line| !line.trim().is_empty()).count()
}

/// words.txt の 1 行を `(正式表記, 読み)` として解釈する。
///
/// コロン無しの英字は読みなし (`None`) を返し、構築時に自動生成する。
fn parse_word_line(line: &str) -> Option<(String, Option<String>)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (target, reading) = if let Some((target, reading)) = line.split_once(':') {
        (target.trim(), Some(reading.trim().to_string()))
    } else if let Some((target, reading)) = line.split_once('：') {
        (target.trim(), Some(reading.trim().to_string()))
    } else {
        (line, None)
    };
    if target.is_empty() {
        return None;
    }
    let reading = match reading {
        Some(reading) if reading.is_empty() => return None,
        Some(reading) => Some(reading),
        // コロン無しは読みなし。構築時に英字の推定読み・漢字の IME 読みを作る。
        None => None,
    };
    Some((target.to_string(), reading))
}

/// 設定画面から単語を 1 件追加する。
///
/// 読みが空なら正式表記だけを書き、読みは登録時に自動生成する。
pub(crate) fn add_word(path: &Path, target: &str, reading: Option<&str>) -> Result<(), String> {
    let target = target.trim();
    let reading = reading.map(str::trim).filter(|reading| !reading.is_empty());
    if target.is_empty() {
        return Err("単語を入力してください".to_string());
    }
    if target.contains(['\n', '\r', ':', '：'])
        || reading.is_some_and(|reading| reading.contains(['\n', '\r', ':', '：']))
    {
        return Err("単語・読みに改行やコロンは使えません".to_string());
    }
    let existing = read_utf8_bom(path).unwrap_or_default();
    let key = (target.to_string(), reading.map(ToString::to_string));
    if existing
        .lines()
        .filter_map(parse_word_line)
        .any(|entry| entry == key)
    {
        return Err("同じ単語が既に登録されています".to_string());
    }
    let mut text = existing;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    match reading {
        Some(reading) => text.push_str(&format!("{target} : {reading}\n")),
        None => text.push_str(&format!("{target}\n")),
    }
    fs::write(path, text).map_err(|exc| format!("words.txt を更新できません: {exc}"))
}

/// 設定画面から単語を 1 件削除する。コメントと他の行はそのまま残す。
pub(crate) fn remove_word(
    path: &Path,
    target: &str,
    reading: Option<&str>,
) -> Result<usize, String> {
    let reading = reading.filter(|reading| !reading.is_empty());
    let Some(text) = read_utf8_bom(path) else {
        return Ok(0);
    };
    let mut removed = 0usize;
    let mut kept = String::with_capacity(text.len());
    for line in text.lines() {
        let matches = parse_word_line(line)
            .map(|(entry_target, entry_reading)| {
                entry_target == target && entry_reading.as_deref() == reading
            })
            .unwrap_or(false);
        if matches {
            removed += 1;
        } else {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    if removed > 0 {
        fs::write(path, kept).map_err(|exc| format!("words.txt を更新できません: {exc}"))?;
    }
    Ok(removed)
}

/// `replacements.json` を読み込む。存在しなければ空のテンプレートを生成する。
pub(crate) fn load_external_replacements(path: &Path) -> Vec<(String, String)> {
    if !path.exists() {
        if let Err(exc) = fs::write(path, "{}\n") {
            crate::warn!(
                "置換辞書テンプレートを生成できません: {} ({exc})",
                path.display()
            );
        } else {
            crate::info!("置換辞書テンプレートを生成しました: {}", path.display());
        }
        return Vec::new();
    }

    let Some(text) = read_utf8_bom(path) else {
        crate::warn!("置換辞書を読み込めません: {}", path.display());
        return Vec::new();
    };
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(exc) => {
            crate::warn!("置換辞書を読み込めません ({}): {exc}", path.display());
            return Vec::new();
        }
    };
    let Some(map) = value.as_object() else {
        crate::warn!(
            "置換辞書は JSON オブジェクトである必要があります: {}",
            path.display()
        );
        return Vec::new();
    };

    let mut result = Vec::with_capacity(map.len());
    for (key, value) in map {
        match value.as_str() {
            Some(value) if !key.is_empty() => {
                result.push((key.clone(), value.to_string()));
            }
            _ => crate::warn!("置換辞書の不正な項目を無視します: {key:?} -> {value:?}"),
        }
    }
    result
}

fn is_ascii_word(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '+' | '/' | '-'))
}

/// `words.txt` を解析する。存在しなければ空リスト。
///
/// 1 行 1 語でよい。`正式表記 : 代表読み` と書けば読みを固定できる。
/// コロン無しの英字は読みを自動生成し、日本語は語自体を読みとして扱う。
/// 重複行は無視する。
pub(crate) fn load_words(path: &Path) -> Vec<WordEntry> {
    let Some(text) = read_utf8_bom(path) else {
        return Vec::new();
    };

    let mut entries: Vec<WordEntry> = Vec::new();
    let mut seen: HashSet<(String, Option<String>)> = HashSet::new();
    for (line_no, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (target, reading) = if let Some((target, reading)) = line.split_once(':') {
            (target.trim(), Some(reading.trim().to_string()))
        } else if let Some((target, reading)) = line.split_once('：') {
            (target.trim(), Some(reading.trim().to_string()))
        } else {
            (line, None)
        };

        let reading = match reading {
            Some(reading) if target.is_empty() || reading.is_empty() => {
                crate::warn!(
                    "{}:{}: 正式表記または読みが空のため無視します",
                    path.display(),
                    line_no + 1
                );
                continue;
            }
            Some(reading) => Some(reading),
            // コロン無しは読みなし。構築時に自動生成する。
            None => None,
        };

        if target.is_empty() {
            continue;
        }
        let key = (target.to_string(), reading.clone());
        if !seen.insert(key.clone()) {
            continue;
        }
        entries.push(WordEntry {
            target: key.0,
            reading: key.1,
        });
    }
    entries
}

/// 英字の正式表記→読みの対応を作る。
fn lexicon_for(words: &[WordEntry]) -> HashMap<String, String> {
    let mut lexicon: HashMap<String, String> = HashMap::new();
    for entry in words {
        if !is_ascii_word(&entry.target) {
            continue;
        }
        let Some(reading) = entry.reading.as_deref() else {
            continue;
        };
        let key = compact_latin(&entry.target);
        if !key.is_empty() && !reading.is_empty() {
            lexicon.entry(key).or_insert_with(|| reading.to_string());
        }
    }
    lexicon
}

/// 設定画面の読みプレビュー用。既存の読みを優先し、無ければ推定する。
pub(crate) fn infer_reading(target: &str, words: &[WordEntry]) -> String {
    let target = target.trim();
    if target.is_empty() {
        return String::new();
    }
    if let Some(entry) = words.iter().find(|entry| entry.target == target)
        && let Some(reading) = entry.reading.as_deref()
        && !reading.is_empty()
    {
        return reading.to_string();
    }
    if is_ascii_word(target) {
        return auto_reading(target, &lexicon_for(words));
    }
    if !target.chars().any(is_kanji_char) {
        return fold_kana_key(target);
    }
    crate::ime::reading(target)
        .map(|reading| fold_kana_key(&reading))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 整形
// ---------------------------------------------------------------------------
/// 認識結果の整形器。
///
/// タグ除去 → 空白正規化 → 完全一致置換 (原文・音韻) → ファジー置換 →
/// 英日境界補正、の順に適用する。完全一致を先に適用し、置換した範囲を
/// ファジー一致から保護することで、登録済みの読みが別語に奪われない。
pub(crate) struct TextFormatter {
    remove_tags: bool,
    remove_ja_spaces: bool,
    fuzzy: bool,
    fuzzy_threshold: f64,
    /// 長いキー順 (安定ソート)。1 回スキャンで比較するため文字単位で持つ。
    exact: Vec<(Vec<char>, String)>,
    /// ひらがな→カタカナ・英字→カナを畳んだ完全一致キー。
    exact_phonetic: Vec<(Vec<char>, String)>,
    /// 読みが長い順 (安定ソート)。
    fuzzy_entries: Vec<FuzzyEntry>,
    /// 英字トークンをカナへ変換するための読み辞書。
    ///
    /// 辞書に正式表記と読みの組があれば、認識結果に英字が混ざっていても
    /// 「GitHub」を「ギットハブ」として比較できる。
    lexicon: HashMap<String, String>,
}

/// ファジー一致の 1 候補。
struct FuzzyEntry {
    reading: Vec<char>,
    target: String,
    /// 正式表記から自動生成した読み。手入力の読みより弱く扱う。
    generated: bool,
}

/// 辞書の読みと比較するための音韻表現。
///
/// 英字・数字・漢数字をカナへ開き、空白や記号を落とす。各文字が元テキストの
/// どの範囲から来たかを持ち、置換時に元の表記へ戻せるようにする。
struct PhoneticText {
    chars: Vec<char>,
    /// 畳む前の文字。助詞と語尾の境界判定に使う。
    raw: Vec<char>,
    spans: Vec<(usize, usize)>,
}

impl PhoneticText {
    /// 音韻表現の `[start, end)` に対応する元テキストの範囲。
    fn original_span(&self, start: usize, end: usize) -> (usize, usize) {
        (self.spans[start].0, self.spans[end - 1].1)
    }
}

impl TextFormatter {
    /// 辞書としきい値から整形器を構築する。
    ///
    /// `fuzzy` が false のときは完全一致だけを適用する。
    /// `fuzzy_threshold` は 0–100 に丸められる。読みが
    /// [`FUZZY_MIN_CHARS`] 未満の項目はファジー対象外。
    pub(crate) fn new(
        replacements: &[(String, String)],
        words: &[WordEntry],
        fuzzy_threshold: f64,
        fuzzy: bool,
        remove_tags: bool,
        remove_ja_spaces: bool,
    ) -> Self {
        let threshold = fuzzy_threshold.clamp(0.0, 100.0);

        let mut exact: Vec<(String, String)> = Vec::new();
        for (key, value) in replacements {
            if key.is_empty() {
                continue;
            }
            upsert(&mut exact, key, value);
        }

        // 正式表記→読みの対応を先に集める。単語だけ登録された英字は、
        // この辞書と内蔵の読みからカナ読みを組み立てる。
        let mut lexicon = lexicon_for(words);

        let mut exact_phonetic: Vec<(String, String)> = Vec::new();
        for (key, value) in replacements {
            if key.is_empty() {
                continue;
            }
            // 短い置換キーまでカナ表記を畳むと、普通のカタカナ語を
            // 巻き込む。長いフレーズだけ表記揺れを吸収する。
            let key = if char_len(key) >= FUZZY_LENIENT_MIN_CHARS {
                fold_kana_key(key)
            } else {
                key.clone()
            };
            if !key.is_empty() {
                upsert(&mut exact_phonetic, &key, value);
            }
        }
        let mut fuzzy_entries: Vec<FuzzyEntry> = Vec::new();
        let mut seen_fuzzy: HashSet<(String, String)> = HashSet::new();

        for entry in words {
            match &entry.reading {
                None => {
                    // コロン無しの英字は完全一致のみ (既存の置換を上書きしない)
                    if !exact.iter().any(|(key, _)| key == &entry.target) {
                        exact.push((entry.target.clone(), entry.target.clone()));
                    }
                    if !fuzzy {
                        continue;
                    }
                    let ascii = is_ascii_word(&entry.target);
                    let reading = if ascii {
                        auto_reading(&entry.target, &lexicon)
                    } else {
                        // 漢字語は Windows IME の読みを使う。取得できなければ
                        // 語自体を読みとして扱い、完全一致だけを残す。
                        crate::ime::reading(&entry.target).unwrap_or_else(|| entry.target.clone())
                    };
                    if reading.is_empty() {
                        continue;
                    }
                    if ascii {
                        let key = compact_latin(&entry.target);
                        if !key.is_empty() {
                            lexicon.entry(key).or_insert_with(|| reading.clone());
                        }
                    }
                    let key = if ascii && char_len(&reading) < FUZZY_MIN_CHARS {
                        reading.clone()
                    } else {
                        fold_kana_key(&reading)
                    };
                    if !key.is_empty() {
                        upsert(&mut exact_phonetic, &key, &entry.target);
                    }
                    push_fuzzy(
                        &mut fuzzy_entries,
                        &mut seen_fuzzy,
                        &reading,
                        &entry.target,
                        ascii,
                    );
                }
                Some(reading) => {
                    upsert(&mut exact, reading, &entry.target);
                    // 英字の正式表記は、読みをカナへ畳んだ完全一致でも拾う。
                    // 短い読みは普通のカタカナ語と衝突しやすいので畳まない。
                    let key = if char_len(reading) >= FUZZY_MIN_CHARS {
                        fold_kana_key(reading)
                    } else {
                        reading.clone()
                    };
                    if !key.is_empty() {
                        upsert(&mut exact_phonetic, &key, &entry.target);
                    }
                    if fuzzy {
                        push_fuzzy(
                            &mut fuzzy_entries,
                            &mut seen_fuzzy,
                            reading,
                            &entry.target,
                            false,
                        );
                    }
                }
            }
        }

        let mut order: Vec<usize> = (0..exact.len()).collect();
        order.sort_by_key(|&index| std::cmp::Reverse(char_len(&exact[index].0)));
        let exact: Vec<(Vec<char>, String)> = order
            .into_iter()
            .map(|index| {
                let (key, target) = &exact[index];
                (key.chars().collect(), target.clone())
            })
            .collect();

        let mut order: Vec<usize> = (0..exact_phonetic.len()).collect();
        order.sort_by_key(|&index| std::cmp::Reverse(char_len(&exact_phonetic[index].0)));
        let exact_phonetic: Vec<(Vec<char>, String)> = order
            .into_iter()
            .map(|index| {
                let (key, target) = &exact_phonetic[index];
                (key.chars().collect(), target.clone())
            })
            .collect();

        fuzzy_entries.sort_by_key(|entry| std::cmp::Reverse(entry.reading.len()));

        Self {
            remove_tags,
            remove_ja_spaces,
            fuzzy,
            fuzzy_threshold: threshold,
            exact,
            exact_phonetic,
            fuzzy_entries,
            lexicon,
        }
    }

    /// 生の認識結果を整形して返す。空入力は空文字列。
    pub(crate) fn format(&self, text: &str) -> String {
        self.format_with(text, true)
    }

    /// キャッシュ済みの IME 読みだけを使い、キャッシュミスでは IME を呼ばない。
    ///
    /// ライブプレビューの途中表示向け。重い IME 参照でワーカーを止めず、
    /// 確定時の `format()` で改めて読みを解決する。
    pub(crate) fn format_cached_ime(&self, text: &str) -> String {
        self.format_with(text, false)
    }

    fn format_with(&self, text: &str, allow_ime_lookup: bool) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut text = text.to_string();
        if self.remove_tags {
            text = remove_tags(&text);
            text = remove_special_tokens(&text);
        }
        text = text.replace('\u{3000}', " ");
        text = collapse_whitespace(&text);
        if self.remove_ja_spaces {
            text = remove_ja_spaces(&text);
        }
        // 完全一致を先に適用し、登録済みの読みがファジー一致に奪われないようにする。
        let (mut text, protected) = self.apply_exact_all(&text, allow_ime_lookup);
        if self.fuzzy
            && let Some(replaced) = self.apply_fuzzy(&text, &protected, allow_ime_lookup)
        {
            text = replaced;
        }
        text = normalize_ascii_japanese_boundaries(&text);
        text.trim().to_string()
    }

    /// 原文の完全一致と、音韻表現の完全一致を 1 回で適用する。
    ///
    /// 置換した範囲を返し、ファジー一致が同じ箇所を書き換えないようにする。
    fn apply_exact_all(&self, text: &str, allow_ime_lookup: bool) -> (String, Vec<(usize, usize)>) {
        let chars: Vec<char> = text.chars().collect();
        let mut selected: Vec<(usize, usize, String)> = Vec::new();
        selected.extend(self.raw_exact_spans(&chars));
        if !self.exact_phonetic.is_empty() {
            let phonetic = self.phoneticize(text, allow_ime_lookup);
            selected.extend(self.phonetic_exact_spans(&phonetic));
        }
        if selected.is_empty() {
            return (text.to_string(), Vec::new());
        }
        selected.sort_by(|a, b| a.0.cmp(&b.0).then((b.1 - b.0).cmp(&(a.1 - a.0))));
        render_spans_protected(&chars, &selected)
    }

    /// 完全一致キーを原文の 1 回スキャンで置換する。
    ///
    /// 各位置で最長のキーを選び、置換後の文字列は再走査しない。
    /// 短いキーは [`is_exact_key_boundary`] を通した場合だけ一致する。
    fn raw_exact_spans(&self, chars: &[char]) -> Vec<(usize, usize, String)> {
        if self.exact.is_empty() {
            return Vec::new();
        }
        let mut selected: Vec<(usize, usize, String)> = Vec::new();
        let mut index = 0;
        while index < chars.len() {
            let mut matched: Option<(&[char], &str)> = None;
            for (key, target) in &self.exact {
                // 先頭文字で大半のキーを捨てる。
                if key[0] != chars[index] || index + key.len() > chars.len() {
                    continue;
                }
                let end = index + key.len();
                if chars[index..end] == key[..] && is_exact_key_boundary(chars, index, end) {
                    matched = Some((key, target.as_str()));
                    break;
                }
            }
            match matched {
                Some((key, target)) => {
                    let end = index + key.len();
                    selected.push((index, end, target.to_string()));
                    index = end;
                }
                None => index += 1,
            }
        }
        selected
    }

    /// ひらがな・英字・数字を畳んだ完全一致。
    ///
    /// 認識結果がカタカナでも辞書の読みがひらがなで一致し、
    /// 「GitHub」のような英字トークンも辞書の読みへ開いて比較できる。
    fn phonetic_exact_spans(&self, phonetic: &PhoneticText) -> Vec<(usize, usize, String)> {
        let mut selected: Vec<(usize, usize, String)> = Vec::new();
        let mut index = 0;
        while index < phonetic.chars.len() {
            let mut matched: Option<(&[char], &str)> = None;
            for (key, target) in &self.exact_phonetic {
                if key[0] != phonetic.chars[index] || index + key.len() > phonetic.chars.len() {
                    continue;
                }
                let end = index + key.len();
                if phonetic.chars[index..end] == key[..]
                    && is_exact_key_boundary(&phonetic.raw, index, end)
                {
                    matched = Some((key, target.as_str()));
                    break;
                }
            }
            match matched {
                Some((key, target)) => {
                    let end = index + key.len();
                    let (start, end) = phonetic.original_span(index, end);
                    selected.push((start, end, target.to_string()));
                    index += key.len();
                }
                None => index += 1,
            }
        }
        selected
    }

    /// ファジー一致で置換した文字列を返す。置換が無ければ `None`。
    fn apply_fuzzy(
        &self,
        text: &str,
        protected: &[(usize, usize)],
        allow_ime_lookup: bool,
    ) -> Option<String> {
        if self.fuzzy_entries.is_empty() || text.is_empty() {
            return None;
        }
        let phonetic = self.phoneticize(text, allow_ime_lookup);
        let text_chars = &phonetic.chars;
        let text_len = text_chars.len();
        let original_chars: Vec<char> = text.chars().collect();
        let original_len = original_chars.len();

        // (score, match_len, start, entry)
        let mut candidates: Vec<(f64, usize, usize, &FuzzyEntry)> = Vec::new();
        let mut ratio_scratch = EditScratch::default();
        for entry in &self.fuzzy_entries {
            let reading = &entry.reading;
            let reading_len = reading.len();
            if reading_len == 0 {
                continue;
            }
            // 走査し得る最短ウィンドウより短いテキストは比較しない。
            let min_match_len = reading_len.saturating_sub(FUZZY_LENGTH_SLACK).max(1);
            if text_len < min_match_len {
                continue;
            }

            let Some((mut score, start, mut end)) =
                partial_ratio_alignment(reading, text_chars, &mut ratio_scratch)
            else {
                continue;
            };
            if end <= start {
                continue;
            }

            // 末尾の助詞は置換に巻き込まず、元のテキストに残す。
            if is_particle(phonetic.raw[end - 1]) {
                end -= 1;
                if end <= start {
                    continue;
                }
                score = ratio_scratch.ratio(reading, &text_chars[start..end]);
            }

            // partial_ratio は短い断片でも 100 になり得るため、
            // コア長が読みの ±FUZZY_LENGTH_SLACK 文字に収まることを要求する。
            let core_len = end - start;
            if core_len < reading_len.saturating_sub(FUZZY_LENGTH_SLACK).max(1)
                || core_len > reading_len + FUZZY_LENGTH_SLACK
            {
                continue;
            }
            if !is_fuzzy_core_boundary(&phonetic.raw, start, end) {
                continue;
            }

            // 読みが長い語は揺れを拾いやすくするため、しきい値を緩和する。
            // 自動生成した読みは誤爆しやすいので、緩和幅を小さくする。
            // 長い読みでも、一致した断片が短すぎる場合は緩めない。
            // 「CI」(シーアイ) が CLion (シーライオン) に化けるのを防ぐ。
            let lenient = reading_len >= FUZZY_LENIENT_MIN_CHARS && core_len >= 5;
            let threshold = if entry.generated {
                if lenient {
                    self.fuzzy_threshold.min(FUZZY_GENERATED_THRESHOLD)
                } else {
                    self.fuzzy_threshold.max(FUZZY_SHORT_THRESHOLD)
                }
            } else if lenient {
                self.fuzzy_threshold.min(FUZZY_LENIENT_THRESHOLD)
            } else {
                self.fuzzy_threshold.max(FUZZY_SHORT_THRESHOLD)
            };
            if score <= threshold {
                continue;
            }
            candidates.push((score, end - start, start, entry));
        }

        if candidates.is_empty() {
            return None;
        }

        // 登録読みが長い単語を優先し、次にマッチ長、類似度、開始位置の早い順。
        candidates.sort_by(|a, b| {
            a.3.reading
                .len()
                .cmp(&b.3.reading.len())
                .reverse()
                .then(b.1.cmp(&a.1))
                .then(b.0.total_cmp(&a.0))
                .then(a.2.cmp(&b.2))
        });

        let mut occupied = vec![false; text_len];
        let mut occupied_original = vec![false; original_len];
        let mut selected: Vec<(usize, usize, String)> = Vec::new();
        for (_score, match_len, start, entry) in candidates {
            let end = start + match_len;
            if end > text_len || occupied[start..end].iter().any(|&used| used) {
                continue;
            }
            let (original_start, original_end) = phonetic.original_span(start, end);
            if original_end > original_len
                || original_start >= original_end
                || occupied_original[original_start..original_end]
                    .iter()
                    .any(|&used| used)
                || is_common_ja_word(&original_chars[original_start..original_end])
                || protected
                    .iter()
                    .any(|(start, end)| original_start < *end && *start < original_end)
            {
                continue;
            }
            for slot in &mut occupied[start..end] {
                *slot = true;
            }
            for slot in &mut occupied_original[original_start..original_end] {
                *slot = true;
            }
            selected.push((original_start, original_end, entry.target.clone()));
        }

        if selected.is_empty() {
            return None;
        }
        selected.sort_by_key(|item| item.0);
        Some(render_spans(&original_chars, &selected))
    }

    /// 認識結果を、英字・数字・漢数字をカナへ開いた音韻表現へ変換する。
    fn phoneticize(&self, text: &str, allow_ime_lookup: bool) -> PhoneticText {
        let chars: Vec<char> = text.chars().collect();
        let mut out: Vec<char> = Vec::with_capacity(chars.len());
        let mut raw: Vec<char> = Vec::with_capacity(chars.len());
        let mut spans: Vec<(usize, usize)> = Vec::with_capacity(chars.len());
        let mut index = 0;
        while index < chars.len() {
            let c = chars[index];
            if is_latin_token_char(c) {
                let start = index;
                while index < chars.len() && is_latin_token_char(chars[index]) {
                    index += 1;
                }
                let token: String = chars[start..index].iter().collect();
                let reading = token_reading(&token, &self.lexicon);
                for ch in reading.chars() {
                    out.push(normalize_kana_char(ch));
                    raw.push(normalize_kana_char(ch));
                    spans.push((start, index));
                }
                continue;
            }
            if let Some(reading) = char_reading(c) {
                for ch in reading.chars() {
                    out.push(normalize_kana_char(ch));
                    raw.push(normalize_kana_char(ch));
                    spans.push((index, index + 1));
                }
            } else if is_kanji_char(c) {
                // 漢字の連続を IME で読みへ開く。数字・助数詞などは
                // `char_reading` が先に処理している。
                let start = index;
                while index < chars.len()
                    && is_kanji_char(chars[index])
                    && char_reading(chars[index]).is_none()
                {
                    index += 1;
                }
                let run: String = chars[start..index].iter().collect();
                // 1 文字の漢字まで IME へ問い合わせると、通常の日本語で
                // 呼び出しが増えすぎる。複数文字の語だけ読みを開く。
                let reading = if run.chars().count() >= 2 {
                    if allow_ime_lookup {
                        crate::ime::reading(&run)
                    } else {
                        crate::ime::reading_cached(&run)
                    }
                } else {
                    None
                };
                if let Some(reading) = reading {
                    for ch in reading.chars() {
                        out.push(normalize_kana_char(ch));
                        raw.push(normalize_kana_char(ch));
                        spans.push((start, index));
                    }
                } else {
                    for (offset, &ch) in chars[start..index].iter().enumerate() {
                        out.push(ch);
                        raw.push(ch);
                        spans.push((start + offset, start + offset + 1));
                    }
                }
                continue;
            } else if is_kana(c) {
                out.push(normalize_kana_char(c));
                raw.push(c);
                spans.push((index, index + 1));
            } else if is_ja_char(c) {
                out.push(c);
                raw.push(c);
                spans.push((index, index + 1));
            }
            index += 1;
        }
        PhoneticText {
            chars: out,
            raw,
            spans,
        }
    }
}

/// 完全一致の置換結果と、置換した出力範囲を返す。
fn render_spans_protected(
    chars: &[char],
    selected: &[(usize, usize, String)],
) -> (String, Vec<(usize, usize)>) {
    let mut out = String::with_capacity(chars.len() + selected.len() * 8);
    let mut protected = Vec::with_capacity(selected.len());
    let mut position = 0;
    let mut out_len = 0;
    for (start, end, target) in selected {
        if *start < position || *end <= *start || *end > chars.len() {
            continue;
        }
        for c in &chars[position..*start] {
            out.push(*c);
            out_len += 1;
        }
        let replacement = with_boundary_spaces(chars, *start, *end, target);
        let replacement_len = replacement.chars().count();
        protected.push((out_len, out_len + replacement_len));
        out.push_str(&replacement);
        out_len += replacement_len;
        position = *end;
    }
    for c in &chars[position..] {
        out.push(*c);
    }
    (out, protected)
}

/// 選択済みの元テキスト範囲を置換して文字列を組み立てる。
fn render_spans(chars: &[char], selected: &[(usize, usize, String)]) -> String {
    let mut out = String::with_capacity(chars.len() + selected.len() * 8);
    let mut position = 0;
    for (start, end, target) in selected {
        if *start < position || *end <= *start || *end > chars.len() {
            continue;
        }
        out.extend(&chars[position..*start]);
        out.push_str(&with_boundary_spaces(chars, *start, *end, target));
        position = *end;
    }
    out.extend(&chars[position..]);
    out
}

/// ファジー候補を重複なく追加する。
fn push_fuzzy(
    entries: &mut Vec<FuzzyEntry>,
    seen: &mut HashSet<(String, String)>,
    reading: &str,
    target: &str,
    generated: bool,
) {
    let reading = fold_kana_key(reading);
    if reading.chars().count() < FUZZY_MIN_CHARS || target.chars().count() < 2 {
        return;
    }
    // 日本語の語を同じ読みへ寄せるだけの項目は、普通の語を近い別語へ
    // 書き換えるだけなのでファジー対象にしない。
    if !is_ascii_word(target) && fold_kana_key(target) == reading {
        return;
    }
    if !seen.insert((reading.clone(), target.to_string())) {
        return;
    }
    entries.push(FuzzyEntry {
        reading: reading.chars().collect(),
        target: target.to_string(),
        generated,
    });
}

/// ひらがな→カタカナに畳み、空白を除いた読み。
fn fold_kana_key(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .map(normalize_kana_char)
        .collect()
}

/// ひらがなをカタカナへ揃える。比較時の表記揺れを減らす。
fn normalize_kana_char(c: char) -> char {
    match c {
        '\u{3041}'..='\u{3096}' => char::from_u32(c as u32 + 0x60).unwrap_or(c),
        '\u{309d}' => '\u{30fd}',
        '\u{309e}' => '\u{30fe}',
        _ => c,
    }
}

fn is_kana(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{30ff}'
        | '\u{31f0}'..='\u{31ff}'
        | '\u{ff66}'..='\u{ff9f}')
}

/// 英字トークンの一部として扱う文字。
fn is_latin_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '/' | '#')
}

/// 読み辞書のキー。大小文字・区切り文字の揺れを吸収する。
fn compact_latin(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '/' | '#'))
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// 認識結果の 1 文字を読みへ開く。
///
/// 漢数字は位取り (十・百・千) を落として数字ごとに読む。製品名の
/// 「365」を「サンロクゴ」と読む形に合わせるため。子・産のような
/// 認識されやすい漢字も限定的にカナへ寄せる。
fn char_reading(c: char) -> Option<&'static str> {
    Some(match c {
        '0'..='9' => DIGIT_READINGS[(c as u8 - b'0') as usize],
        '一' => "イチ",
        '二' => "ニ",
        '三' => "サン",
        '四' => "ヨン",
        '五' => "ゴ",
        '六' => "ロク",
        '七' => "ナナ",
        '八' => "ハチ",
        '九' => "キュウ",
        '〇' | '零' => "ゼロ",
        '十' | '百' | '千' | '万' | '億' => "",
        '個' => "コ",
        '人' => "ニン",
        '円' => "エン",
        '台' => "ダイ",
        '本' => "ホン",
        '回' | '階' => "カイ",
        '歳' => "サイ",
        '月' => "ガツ",
        '日' => "ニチ",
        '時' => "ジ",
        '分' => "フン",
        '秒' => "ビョウ",
        '子' => "コ",
        '産' => "サン",
        _ => return None,
    })
}

const DIGIT_READINGS: [&str; 10] = [
    "ゼロ",
    "イチ",
    "ニ",
    "サン",
    "ヨン",
    "ゴ",
    "ロク",
    "ナナ",
    "ハチ",
    "キュウ",
];

fn letter_reading(c: char) -> Option<&'static str> {
    Some(match c.to_ascii_lowercase() {
        'a' => "エー",
        'b' => "ビー",
        'c' => "シー",
        'd' => "ディー",
        'e' => "イー",
        'f' => "エフ",
        'g' => "ジー",
        'h' => "エイチ",
        'i' => "アイ",
        'j' => "ジェイ",
        'k' => "ケー",
        'l' => "エル",
        'm' => "エム",
        'n' => "エヌ",
        'o' => "オー",
        'p' => "ピー",
        'q' => "キュー",
        'r' => "アール",
        's' => "エス",
        't' => "ティー",
        'u' => "ユー",
        'v' => "ブイ",
        'w' => "ダブリュー",
        'x' => "エックス",
        'y' => "ワイ",
        'z' => "ゼット",
        _ => return None,
    })
}

/// 内蔵の読み。`words.txt` に無い一般的な製品名を単語だけで登録しても
/// 読みが作れるようにする。
fn builtin_reading(key: &str) -> Option<&'static str> {
    Some(match key {
        // AI / 開発ツール
        "chatgpt" => "チャットジーピーティー",
        "openai" => "オープンエーアイ",
        "anthropic" => "アンスロピック",
        "claude" => "クロード",
        "gemini" => "ジェミニ",
        "copilot" => "コパイロット",
        "githubcopilot" => "ギットハブコパイロット",
        "github" => "ギットハブ",
        "gitlab" => "ギットラボ",
        "git" => "ギット",
        "hub" => "ハブ",
        "sharepoint" => "シェアポイント",
        "onedrive" => "ワンドライブ",
        "teams" => "チームズ",
        "microsoft" => "マイクロソフト",
        "microsoft365" => "マイクロソフトサンロクゴ",
        "m365" => "エムサンロクゴ",
        "windows" => "ウィンドウズ",
        "linux" => "リナックス",
        "ubuntu" => "ウブントゥ",
        "debian" => "デビアン",
        "android" => "アンドロイド",
        "chrome" => "クローム",
        "firefox" => "ファイアフォックス",
        "safari" => "サファリ",
        "edge" => "エッジ",
        "iphone" => "アイフォーン",
        "ipad" => "アイパッド",
        "macos" => "マックオーエス",
        "ios" => "アイオーエス",
        "office" => "オフィス",
        "excel" => "エクセル",
        "word" => "ワード",
        "powerpoint" => "パワーポイント",
        "outlook" => "アウトルック",
        "cursor" => "カーソル",
        "windsurf" => "ウィンドサーフ",
        "perplexity" => "パープレキシティ",
        "huggingface" => "ハギングフェイス",
        "ollama" => "オラマ",
        "llama" => "ラマ",
        "mistral" => "ミストラル",
        "deepseek" => "ディープシーク",
        "notion" => "ノーション",
        "figma" => "フィグマ",
        "slack" => "スラック",
        "zoom" => "ズーム",
        "discord" => "ディスコード",
        "canva" => "キャンバ",
        "miro" => "ミロ",
        "asana" => "アサナ",
        "trello" => "トレロ",
        "jira" => "ジラ",
        "confluence" => "コンフルエンス",
        "descript" => "ディスクリプト",
        "loom" => "ルーム",
        "grammarly" => "グラマリー",
        "deepl" => "ディープエル",
        "raycast" => "レイキャスト",
        // 言語 / フレームワーク
        "typescript" => "タイプスクリプト",
        "javascript" => "ジャバスクリプト",
        "python" => "パイソン",
        "rust" => "ラスト",
        "golang" => "ゴーラング",
        "kotlin" => "コトリン",
        "swift" => "スウィフト",
        "scala" => "スカラ",
        "java" => "ジャバ",
        "ruby" => "ルビー",
        "php" => "ピーエイチピー",
        "elixir" => "エリクサー",
        "haskell" => "ハスケル",
        "dart" => "ダート",
        "react" => "リアクト",
        "vue" => "ヴュー",
        "nuxt" => "ナクスト",
        "svelte" => "スベルト",
        "sveltekit" => "スベルトキット",
        "astro" => "アストロ",
        "angular" => "アンギュラー",
        "next" => "ネクスト",
        "remix" => "リミックス",
        "gatsby" => "ギャツビー",
        "vite" => "ヴィート",
        "webpack" => "ウェブパック",
        "esbuild" => "イーエスビルド",
        "rollup" => "ロールアップ",
        "babel" => "バベル",
        "jest" => "ジェスト",
        "vitest" => "バイテスト",
        "playwright" => "プレイライト",
        "cypress" => "サイプレス",
        "puppeteer" => "パペティア",
        "selenium" => "セレニウム",
        "tailwind" => "テイルウィンド",
        "bootstrap" => "ブートストラップ",
        "sass" => "サス",
        "postcss" => "ポストシーエスエス",
        "tauri" => "タウリ",
        "electron" => "エレクトロン",
        "flutter" => "フラッター",
        // クラウド / インフラ
        "kubernetes" => "クバネティス",
        "docker" => "ドッカー",
        "podman" => "ポッドマン",
        "terraform" => "テラフォーム",
        "ansible" => "アンシブル",
        "pulumi" => "プルミ",
        "helm" => "ヘルム",
        "jenkins" => "ジェンキンス",
        "grafana" => "グラファナ",
        "prometheus" => "プロメテウス",
        "datadog" => "データドッグ",
        "sentry" => "セントリー",
        "jaeger" => "イェーガー",
        "kibana" => "キバナ",
        "snowflake" => "スノーフレイク",
        "bigquery" => "ビッグクエリ",
        "databricks" => "データブリックス",
        "cloudflare" => "クラウドフレア",
        "vercel" => "バーセル",
        "supabase" => "スパベース",
        "netlify" => "ネットリファイ",
        "firebase" => "ファイアベース",
        "firestore" => "ファイアストア",
        "nginx" => "エンジンエックス",
        "apache" => "アパッチ",
        "caddy" => "キャディ",
        "redis" => "レディス",
        "valkey" => "バルキー",
        "postgres" => "ポストグレス",
        "postgresql" => "ポストグレスキューエル",
        "mysql" => "マイエスキューエル",
        "sqlite" => "エスキューライト",
        "mariadb" => "マリアディービー",
        "mongodb" => "モンゴディービー",
        "aws" => "エーダブリューエス",
        "azure" => "アジュール",
        "gcp" => "ジーシーピー",
        // 略語
        "api" => "エーピーアイ",
        "sdk" => "エスディーケー",
        "cli" => "シーエルアイ",
        "ui" => "ユーアイ",
        "ci" => "シーアイ",
        "cd" => "シーディー",
        "ux" => "ユーエックス",
        "db" => "ディービー",
        "sql" => "エスキューエル",
        "html" => "エイチティーエムエル",
        "css" => "シーエスエス",
        "js" => "ジェイエス",
        "ts" => "ティーエス",
        "jsx" => "ジェイエスエックス",
        "tsx" => "ティーエスエックス",
        "json" => "ジェイソン",
        "yaml" => "ヤムル",
        "xml" => "エックスエムエル",
        "http" => "エイチティーティーピー",
        "https" => "エイチティーティーピーエス",
        "url" => "ユーアールエル",
        "id" => "アイディー",
        "os" => "オーエス",
        "ml" => "エムエル",
        "llm" => "エルエルエム",
        "gpu" => "ジーピーユー",
        "cpu" => "シーピーユー",
        "ram" => "ラム",
        "rom" => "ロム",
        "ssh" => "エスエスエイチ",
        "dns" => "ディーエヌエス",
        "tcp" => "ティーシーピー",
        "udp" => "ユーディーピー",
        "vpn" => "ブイピーエヌ",
        "jwt" => "ジェイダブリューティー",
        "oauth" => "オーオース",
        "saml" => "サムル",
        "ldap" => "エルダップ",
        "mfa" => "エムエフエー",
        "sso" => "エスエスオー",
        _ => return None,
    })
}

/// 英字の正式表記から読みを組み立てる。
fn auto_reading(target: &str, lexicon: &HashMap<String, String>) -> String {
    token_reading(target, lexicon)
}

/// 英字トークンをカナ読みへ変換する。
fn token_reading(token: &str, lexicon: &HashMap<String, String>) -> String {
    let key = compact_latin(token);
    if let Some(reading) = lexicon.get(&key) {
        return reading.clone();
    }
    if let Some(reading) = builtin_reading(&key) {
        return reading.to_string();
    }
    latin_to_kana(token, lexicon)
}

/// `C++` / `C#` のような記号を含むトークンも読む。
fn latin_to_kana(text: &str, lexicon: &HashMap<String, String>) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut run = String::new();
    for c in chars {
        if c.is_ascii_alphanumeric() {
            run.push(c);
            continue;
        }
        if !run.is_empty() {
            out.push_str(&run_reading(&run, lexicon));
            run.clear();
        }
        match c {
            '+' => out.push_str("プラス"),
            '#' => out.push_str("シャープ"),
            _ => {}
        }
    }
    if !run.is_empty() {
        out.push_str(&run_reading(&run, lexicon));
    }
    out
}

/// 英数字の連続を camelCase / 数字境界で区切って読む。
fn run_reading(run: &str, lexicon: &HashMap<String, String>) -> String {
    let chars: Vec<char> = run.chars().collect();
    let mut out = String::new();
    let mut start = 0;
    for index in 1..chars.len() {
        let prev = chars[index - 1];
        let current = chars[index];
        let next = chars.get(index + 1).copied();
        let boundary = (prev.is_ascii_lowercase() && current.is_ascii_uppercase())
            || (prev.is_ascii_uppercase()
                && current.is_ascii_uppercase()
                && next.is_some_and(|c| c.is_ascii_lowercase()))
            || (prev.is_ascii_alphabetic() && current.is_ascii_digit())
            || (prev.is_ascii_digit() && current.is_ascii_alphabetic());
        if boundary {
            out.push_str(&segment_reading(&chars[start..index], lexicon));
            start = index;
        }
    }
    out.push_str(&segment_reading(&chars[start..], lexicon));
    out
}

fn segment_reading(segment: &[char], lexicon: &HashMap<String, String>) -> String {
    if segment.is_empty() {
        return String::new();
    }
    let text: String = segment.iter().collect();
    if segment.iter().all(|c| c.is_ascii_digit()) {
        return segment
            .iter()
            .map(|c| DIGIT_READINGS[(*c as u8 - b'0') as usize])
            .collect();
    }
    let key = compact_latin(&text);
    if let Some(reading) = lexicon.get(&key) {
        return reading.clone();
    }
    if let Some(reading) = builtin_reading(&key) {
        return reading.to_string();
    }
    if segment.iter().all(|c| c.is_ascii_uppercase()) {
        return segment.iter().filter_map(|c| letter_reading(*c)).collect();
    }
    english_word_to_kana(&text)
}

const ENGLISH_VOWELS: [char; 5] = ['a', 'i', 'u', 'e', 'o'];

fn is_english_vowel(c: char) -> bool {
    ENGLISH_VOWELS.contains(&c)
}

fn kana_row(cons: &str) -> Option<&'static [&'static str; 5]> {
    Some(match cons {
        "k" => &["カ", "キ", "ク", "ケ", "コ"],
        "g" => &["ガ", "ギ", "グ", "ゲ", "ゴ"],
        "s" => &["サ", "シ", "ス", "セ", "ソ"],
        "z" => &["ザ", "ジ", "ズ", "ゼ", "ゾ"],
        "t" => &["タ", "チ", "ツ", "テ", "ト"],
        "d" => &["ダ", "ジ", "ヅ", "デ", "ド"],
        "n" => &["ナ", "ニ", "ヌ", "ネ", "ノ"],
        "h" => &["ハ", "ヒ", "フ", "ヘ", "ホ"],
        "b" => &["バ", "ビ", "ブ", "ベ", "ボ"],
        "p" => &["パ", "ピ", "プ", "ペ", "ポ"],
        "m" => &["マ", "ミ", "ム", "メ", "モ"],
        "r" | "l" => &["ラ", "リ", "ル", "レ", "ロ"],
        "w" => &["ワ", "ウィ", "ウ", "ウェ", "ウォ"],
        "f" => &["ファ", "フィ", "フ", "フェ", "フォ"],
        "v" => &["ヴァ", "ヴィ", "ヴ", "ヴェ", "ヴォ"],
        "y" => &["ヤ", "イ", "ユ", "イェ", "ヨ"],
        "j" => &["ジャ", "ジ", "ジュ", "ジェ", "ジョ"],
        "c" => &["カ", "シ", "ク", "セ", "コ"],
        "ch" => &["チャ", "チ", "チュ", "チェ", "チョ"],
        "sh" => &["シャ", "シ", "シュ", "シェ", "ショ"],
        "th" => &["サ", "シ", "ス", "セ", "ソ"],
        "ph" => &["ファ", "フィ", "フ", "フェ", "フォ"],
        "wh" => &["ワ", "ウィ", "ウ", "ウェ", "ウォ"],
        "ts" => &["ツァ", "ツィ", "ツ", "ツェ", "ツォ"],
        "x" => &["クサ", "クシ", "クス", "クセ", "クソ"],
        _ => return None,
    })
}

fn standalone_kana(c: char) -> &'static str {
    match c {
        'b' => "ブ",
        'c' => "ク",
        'd' => "ド",
        'f' => "フ",
        'g' => "グ",
        'h' => "ハ",
        'j' => "ジ",
        'k' => "ク",
        'l' => "ル",
        'm' => "ム",
        'n' => "ン",
        'p' => "プ",
        'q' => "ク",
        'r' => "ル",
        's' => "ス",
        't' => "ト",
        'v' => "ヴ",
        'w' => "ワ",
        'x' => "クス",
        'y' => "イ",
        'z' => "ズ",
        _ => "",
    }
}

fn standalone_cluster(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut matched = false;
        for (digraph, kana) in [
            ("ch", "チ"),
            ("sh", "シ"),
            ("th", "ス"),
            ("ph", "フ"),
            ("wh", "ワ"),
            ("ck", "ク"),
            ("qu", "ク"),
        ] {
            if let Some(next) = rest.strip_prefix(digraph) {
                out.push_str(kana);
                rest = next;
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        let Some(c) = rest.chars().next() else {
            break;
        };
        out.push_str(standalone_kana(c));
        rest = &rest[c.len_utf8()..];
    }
    out
}

fn split_onset(onset: &str) -> (String, Option<String>) {
    if onset.is_empty() {
        return (String::new(), None);
    }
    if onset == "ck" {
        return ("ッ".to_string(), Some("k".to_string()));
    }
    for digraph in ["ch", "sh", "th", "ph", "wh", "ts"] {
        if let Some(prefix) = onset.strip_suffix(digraph) {
            return (standalone_cluster(prefix), Some(digraph.to_string()));
        }
    }
    let last = onset.chars().next_back().unwrap().to_string();
    let prefix = &onset[..onset.len() - last.len()];
    (standalone_cluster(prefix), Some(last))
}

enum Vowel {
    Short(usize),
    Long(&'static str),
    Oi,
    Au,
}

fn combine_vowel(last: Option<&str>, vowel: &Vowel) -> String {
    let short = |index: usize| -> String {
        let Some(last) = last else {
            return ["ア", "イ", "ウ", "エ", "オ"][index].to_string();
        };
        let last = match (last, index) {
            ("c", 1 | 3) => "s",
            ("g", 1 | 3) => "j",
            _ => last,
        };
        kana_row(last)
            .map(|row| row[index].to_string())
            .unwrap_or_else(|| ["ア", "イ", "ウ", "エ", "オ"][index].to_string())
    };
    match vowel {
        Vowel::Short(index) => short(*index),
        Vowel::Oi => format!("{}イ", short(4)),
        Vowel::Au => format!("{}ウ", short(0)),
        Vowel::Long(kana) => {
            let Some(last) = last else {
                return (*kana).to_string();
            };
            let index = match *kana {
                "エイ" => 3,
                "アイ" | "アー" => 0,
                "イー" => 1,
                "ウー" | "ユー" => 2,
                "オー" => 4,
                _ => 0,
            };
            let last = match (last, index) {
                ("c", 1 | 3) => "s",
                ("g", 1 | 3) => "j",
                _ => last,
            };
            let Some(row) = kana_row(last) else {
                return (*kana).to_string();
            };
            match *kana {
                "エイ" => format!("{}イ", row[3]),
                "アイ" => format!("{}イ", row[0]),
                "アー" | "オー" | "ウー" | "イー" | "ユー" => format!("{}ー", row[index]),
                _ => row[index].to_string(),
            }
        }
    }
}

fn valid_onset(text: &str) -> bool {
    matches!(
        text,
        "b" | "c"
            | "d"
            | "f"
            | "g"
            | "h"
            | "j"
            | "k"
            | "l"
            | "m"
            | "n"
            | "p"
            | "r"
            | "s"
            | "t"
            | "v"
            | "w"
            | "x"
            | "y"
            | "z"
            | "ch"
            | "sh"
            | "th"
            | "ph"
            | "wh"
            | "ck"
            | "ng"
            | "qu"
            | "ts"
            | "bl"
            | "br"
            | "cl"
            | "cr"
            | "dr"
            | "fl"
            | "fr"
            | "gl"
            | "gr"
            | "pl"
            | "pr"
            | "sl"
            | "sm"
            | "sn"
            | "sp"
            | "st"
            | "sw"
            | "tr"
            | "tw"
            | "str"
            | "spr"
            | "scr"
            | "spl"
            | "squ"
            | "thr"
            | "shr"
    )
}

/// 母音間の子音列を coda と次の onset に分ける。
fn split_between(between: &str, last: bool) -> (&str, &str) {
    if between.is_empty() {
        return ("", "");
    }
    if last {
        return (between, "");
    }
    for length in (1..=3.min(between.len())).rev() {
        let suffix = &between[between.len() - length..];
        if valid_onset(suffix) {
            return (&between[..between.len() - length], suffix);
        }
    }
    (between, "")
}

fn coda_kana(coda: &str, next_onset: &str, last: bool) -> String {
    if coda.is_empty() {
        return String::new();
    }
    if !last && coda.chars().count() == 1 && next_onset.starts_with(coda) {
        return "ッ".to_string();
    }
    if coda.ends_with("ght") {
        return "ト".to_string();
    }
    if coda.ends_with("ng") {
        return "ング".to_string();
    }
    if coda.ends_with("ck") {
        return "ック".to_string();
    }
    if coda.ends_with("x") {
        return "ックス".to_string();
    }
    if coda == "mb" {
        return "ム".to_string();
    }
    match coda.chars().next_back().unwrap() {
        'p' => "ップ",
        'b' => "ブ",
        't' => "ット",
        'd' => "ド",
        'k' => "ク",
        'g' => "グ",
        'm' => "ム",
        'n' => "ン",
        's' => "ス",
        'r' | 'l' => "ル",
        'f' => "フ",
        'v' => "ヴ",
        'z' => "ズ",
        'c' | 'q' => "ク",
        _ => "",
    }
    .to_string()
}

/// 英単語をカタカナ読みへ変換する。
///
/// 辞書に読みがある語はこの関数を通らない。ここは「単語だけ登録」された
/// 未知語のための簡易変換で、子音+母音の組を基本に読みを組み立てる。
fn english_word_to_kana(word: &str) -> String {
    let lower: String = word
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_ascii_alphabetic())
        .collect();
    if lower.is_empty() {
        return String::new();
    }

    const SUFFIXES: &[(&str, &str)] = &[
        ("tion", "ション"),
        ("sion", "ジョン"),
        ("ture", "チャー"),
        ("sure", "シャー"),
        ("cious", "シャス"),
        ("cial", "シャル"),
        ("tial", "シャル"),
        ("gious", "ジャス"),
        ("ing", "イング"),
        ("ed", "ド"),
        ("ly", "リー"),
        ("ous", "アス"),
        ("er", "アー"),
        ("or", "オー"),
        ("ar", "アー"),
    ];
    for (suffix, kana) in SUFFIXES {
        if lower.len() > suffix.len()
            && let Some(stem) = lower.strip_suffix(suffix)
        {
            return format!("{}{}", english_word_to_kana(stem), kana);
        }
    }

    let chars: Vec<char> = lower.chars().collect();
    let mut end = chars.len();
    let silent_e = chars.len() >= 3
        && chars[end - 1] == 'e'
        && !is_english_vowel(chars[end - 2])
        && !matches!(chars[end - 2], 'y' | 'w');
    if silent_e {
        end -= 1;
    }
    let mut start = 0;
    if end - start >= 2 {
        match (chars[start], chars[start + 1]) {
            ('k', 'n') | ('g', 'n') | ('w', 'r') | ('p', 's') => start += 1,
            _ => {}
        }
    }

    let mut nuclei: Vec<(usize, usize)> = Vec::new();
    let mut index = start;
    while index < end {
        if is_english_vowel(chars[index]) || (chars[index] == 'y' && index > start) {
            let mut next = index + 1;
            while next < end && (is_english_vowel(chars[next]) || chars[next] == 'y') {
                next += 1;
            }
            nuclei.push((index, next));
            index = next;
        } else {
            index += 1;
        }
    }
    if nuclei.is_empty() {
        return chars[start..end]
            .iter()
            .map(|c| standalone_kana(*c))
            .collect();
    }

    let mut out = String::new();
    let mut previous_end = start;
    for (position, (vowel_start, vowel_end)) in nuclei.iter().enumerate() {
        let last_nucleus = position + 1 == nuclei.len();
        let onset: String = chars[previous_end..*vowel_start].iter().collect();
        let next_vowel = nuclei
            .get(position + 1)
            .map(|(start, _)| *start)
            .unwrap_or(end);
        let between: String = chars[*vowel_end..next_vowel].iter().collect();
        let (mut coda, next_onset) = split_between(&between, last_nucleus);
        let vowel_group: String = chars[*vowel_start..*vowel_end].iter().collect();

        // 母音+r は長音にする (hard → ハード)。
        let mut r_colored = false;
        if vowel_group.chars().count() == 1 && coda.starts_with('r') {
            r_colored = true;
            coda = &coda[1..];
        }

        let magic = silent_e
            && last_nucleus
            && vowel_group.chars().count() == 1
            && coda.chars().count() == 1;
        let vowel = if vowel_group.chars().count() > 1 {
            match vowel_group.as_str() {
                "ai" | "ay" | "ei" | "ey" => Vowel::Long("エイ"),
                "ee" | "ea" | "ie" => Vowel::Long("イー"),
                "oa" | "oe" => Vowel::Long("オー"),
                "oi" | "oy" => Vowel::Oi,
                "oo" => Vowel::Long("ウー"),
                "ou" | "ow" => Vowel::Au,
                "au" | "aw" => Vowel::Long("オー"),
                "ue" | "ew" | "ui" => Vowel::Long("ユー"),
                _ => Vowel::Short(
                    ENGLISH_VOWELS
                        .iter()
                        .position(|c| *c == vowel_group.chars().next().unwrap())
                        .unwrap_or(0),
                ),
            }
        } else {
            let vowel = vowel_group.chars().next().unwrap();
            if vowel == 'y' {
                Vowel::Long("イー")
            } else if magic {
                Vowel::Long(match vowel {
                    'a' => "エイ",
                    'i' => "アイ",
                    'u' => "ユー",
                    'e' => "イー",
                    'o' => "オー",
                    _ => "アー",
                })
            } else if r_colored {
                Vowel::Long(match vowel {
                    'a' | 'e' | 'i' | 'u' => "アー",
                    'o' => "オー",
                    _ => "アー",
                })
            } else {
                Vowel::Short(ENGLISH_VOWELS.iter().position(|c| *c == vowel).unwrap_or(0))
            }
        };

        let (prefix, last) = split_onset(&onset);
        out.push_str(&prefix);
        out.push_str(&combine_vowel(last.as_deref(), &vowel));
        out.push_str(&coda_kana(coda, next_onset, last_nucleus));
        previous_end = next_vowel - next_onset.len();
    }
    out
}

/// Python dict の代入と同じく、既存キーは位置を保ったまま値を更新する。
fn upsert(entries: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some(existing) = entries.iter_mut().find(|(existing, _)| existing == key) {
        existing.1 = value.to_string();
    } else {
        entries.push((key.to_string(), value.to_string()));
    }
}

/// 文字スライス用の編集距離バッファ。複数ウィンドウで行配列を再利用する。
#[derive(Default)]
struct EditScratch {
    previous: Vec<usize>,
    current: Vec<usize>,
}

impl EditScratch {
    /// 編集距離を文字数の和で正規化した類似度 (0–100)。
    fn ratio(&mut self, left: &[char], right: &[char]) -> f64 {
        if left.is_empty() || right.is_empty() {
            return 0.0;
        }
        let distance = self.distance(left, right) as f64;
        let total = (left.len() + right.len()) as f64;
        // rapidfuzz の ratio と同じく、編集距離を「両者の長さの和」で正規化する。
        100.0 * (1.0 - distance / total)
    }

    fn distance(&mut self, left: &[char], right: &[char]) -> usize {
        let columns = right.len();
        self.previous.clear();
        self.previous.extend(0..=columns);
        self.current.clear();
        self.current.resize(columns + 1, 0);

        for (row, &left_char) in left.iter().enumerate() {
            self.current[0] = row + 1;
            for (column, &right_char) in right.iter().enumerate() {
                let substitution = self.previous[column] + usize::from(left_char != right_char);
                let deletion = self.previous[column + 1] + 1;
                let insertion = self.current[column] + 1;
                self.current[column + 1] = substitution.min(deletion).min(insertion);
            }
            std::mem::swap(&mut self.previous, &mut self.current);
        }
        self.previous[columns]
    }
}

/// 部分一致の最良区間 (score, start, end) を返す。
///
/// rapidfuzz の `partial_ratio_alignment` と同じく、読みの長さ ±
/// [`FUZZY_LENGTH_SLACK`] のウィンドウをテキスト全体で走査し、
/// 最も類似する区間を採用する。DP バッファは呼び出し間で再利用し、
/// 長さ・先頭文字/末尾文字から編集距離の下限を出して明らかに劣る
/// ウィンドウは計算前に捨てる。
fn partial_ratio_alignment(
    reading: &[char],
    text: &[char],
    scratch: &mut EditScratch,
) -> Option<(f64, usize, usize)> {
    let reading_len = reading.len();
    if reading_len == 0 || text.is_empty() {
        return None;
    }
    let min_len = reading_len.saturating_sub(FUZZY_LENGTH_SLACK).max(1);
    let max_len = (reading_len + FUZZY_LENGTH_SLACK).min(text.len());
    if min_len > max_len {
        return None;
    }

    let mut best: Option<(f64, usize, usize)> = None;
    for window_len in min_len..=max_len {
        for start in 0..=text.len() - window_len {
            let end = start + window_len;
            let window = &text[start..end];
            let len_diff = reading_len.abs_diff(window_len);
            let boundary_mismatch = if len_diff == 0 {
                if window_len == 1 {
                    usize::from(reading[0] != window[0])
                } else {
                    usize::from(reading[0] != window[0])
                        + usize::from(reading[reading_len - 1] != window[window_len - 1])
                }
            } else {
                0
            };
            let lower_bound = len_diff.max(boundary_mismatch);
            if let Some((best_score, _, _)) = best {
                let upper_bound =
                    100.0 * (1.0 - lower_bound as f64 / (reading_len + window_len) as f64);
                if upper_bound <= best_score {
                    continue;
                }
            }
            let score = scratch.ratio(reading, window);
            if best.is_none_or(|(best_score, _, _)| score > best_score) {
                best = Some((score, start, end));
            }
        }
    }
    best
}

/// 置換語の前後が英日境界なら、読みやすさのため空白を補う。
fn with_boundary_spaces(text: &[char], start: usize, end: usize, replacement: &str) -> String {
    if replacement.is_empty() {
        return String::new();
    }
    let first = replacement.chars().next().unwrap();
    let last = replacement.chars().last().unwrap();
    let mut out = String::with_capacity(replacement.len() + 2);
    if start > 0
        && is_ascii_alpha(first)
        && is_ja_char(text[start - 1])
        && !replacement.starts_with(' ')
    {
        out.push(' ');
    }
    out.push_str(replacement);
    if end < text.len()
        && is_ascii_alpha(last)
        && is_ja_char(text[end])
        && !replacement.ends_with(' ')
    {
        out.push(' ');
    }
    out
}

/// 完全一致キーが語の境界に置かれているか。
///
/// 英数字のキーは前後が英数字でないこと、短い仮名キーは同種の仮名が
/// 連続する語の一部でないことを要求する。助詞 (「ろぐを」「すどで」) は
/// 語の切れ目として扱う。
fn is_exact_key_boundary(text: &[char], start: usize, end: usize) -> bool {
    let first = text[start];
    let last = text[end - 1];
    if first.is_ascii_alphanumeric() && start > 0 && text[start - 1].is_ascii_alphanumeric() {
        return false;
    }
    if last.is_ascii_alphanumeric() && end < text.len() && text[end].is_ascii_alphanumeric() {
        return false;
    }
    if end - start >= EXACT_BOUNDARY_MIN_CHARS {
        return true;
    }
    let Some(script) = kana_script(first) else {
        return true;
    };
    // 「モニター」の「ター」のように、より長い同種仮名語の途中に
    // だけ現れる短いキーは一致させない。助詞が続く場合は語の切れ目。
    if start > 0
        && kana_script(text[start - 1]) == Some(script)
        && !ends_with_boundary_particle(text, start)
    {
        return false;
    }
    if end < text.len()
        && kana_script(text[end]) == Some(script)
        && !starts_with_boundary_particle(text, end)
    {
        return false;
    }
    true
}

/// 境界として扱う助詞。単独で語に付くものを長い順に並べる。
const BOUNDARY_PARTICLES: &[&str] = &[
    "について",
    "に対して",
    "として",
    "によって",
    "ばかり",
    "から",
    "まで",
    "より",
    "だけ",
    "など",
    "でも",
    "しか",
    "ほど",
    "って",
    "で",
    "に",
    "を",
    "は",
    "が",
    "の",
    "と",
    "へ",
    "も",
];

/// `text[start..]` が助詞で始まるか。
fn starts_with_boundary_particle(text: &[char], start: usize) -> bool {
    BOUNDARY_PARTICLES
        .iter()
        .any(|particle| char_starts_with(text, start, particle))
}

/// `text[..end]` が助詞で終わるか。
fn ends_with_boundary_particle(text: &[char], end: usize) -> bool {
    BOUNDARY_PARTICLES.iter().any(|particle| {
        let length = particle.chars().count();
        end >= length && char_starts_with(text, end - length, particle)
    })
}

/// 文字スライスの `start` 位置が `prefix` で始まるか。
fn char_starts_with(text: &[char], start: usize, prefix: &str) -> bool {
    prefix
        .chars()
        .enumerate()
        .all(|(offset, expected)| text.get(start.saturating_add(offset)) == Some(&expected))
}

/// `<|...|>` 形式のモデルタグを除去する。
fn remove_tags(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        // `<|` の後、最初の `|` の直後が `>` のときだけタグとして除去する。
        if chars[index] == '<' && chars.get(index + 1) == Some(&'|') {
            let mut cursor = index + 2;
            while cursor < chars.len() && chars[cursor] != '|' {
                cursor += 1;
            }
            if cursor + 1 < chars.len() && chars[cursor] == '|' && chars[cursor + 1] == '>' {
                index = cursor + 2;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

/// `<s>` / `</s>` / `<unk>` などの特殊トークンを除去する。
fn remove_special_tokens(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let mut matched_len = 0;
        if chars[index] == '<' {
            let mut cursor = index + 1;
            if chars.get(cursor) == Some(&'/') {
                cursor += 1;
            }
            for token in ["s", "unk", "pad", "blank"] {
                let token_chars: Vec<char> = token.chars().collect();
                if cursor + token_chars.len() < chars.len()
                    && token_chars.iter().enumerate().all(|(offset, expected)| {
                        chars[cursor + offset].eq_ignore_ascii_case(expected)
                    })
                    && chars[cursor + token_chars.len()] == '>'
                {
                    matched_len = cursor - index + token_chars.len() + 1;
                    break;
                }
            }
        }
        if matched_len > 0 {
            index += matched_len;
        } else {
            out.push(chars[index]);
            index += 1;
        }
    }
    out
}

/// 連続する空白を 1 つへ畳み、前後の空白を落とす。
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_whitespace = false;
    for c in text.chars() {
        if c.is_whitespace() {
            if !in_whitespace {
                out.push(' ');
                in_whitespace = true;
            }
        } else {
            out.push(c);
            in_whitespace = false;
        }
    }
    out.trim().to_string()
}

/// 日本語同士の間にある空白だけを取り除く。
fn remove_ja_spaces(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index].is_whitespace() {
            let start = index;
            while index < chars.len() && chars[index].is_whitespace() {
                index += 1;
            }
            let prev = out.last().copied();
            let next = chars.get(index).copied();
            if let (Some(prev), Some(next)) = (prev, next)
                && is_ja_char(prev)
                && is_ja_char(next)
            {
                continue;
            }
            out.extend_from_slice(&chars[start..index]);
        } else {
            out.push(chars[index]);
            index += 1;
        }
    }
    out.into_iter().collect()
}

/// 英字と日本語の境界に半角スペースを補い、連続する空白を 1 つに畳む。
fn normalize_ascii_japanese_boundaries(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    for (index, &c) in chars.iter().enumerate() {
        // ` {2,}` -> " " と同じ (タブ等は既に空白へ畳まれている)。
        if c != ' ' || !out.ends_with(' ') {
            out.push(c);
        }
        if let Some(&next) = chars.get(index + 1)
            && ((is_ascii_alpha(c) && is_ja_char(next)) || (is_ja_char(c) && is_ascii_alpha(next)))
        {
            out.push(' ');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn formatter() -> TextFormatter {
        let words = vec![
            WordEntry {
                target: "GitHub Actions".to_string(),
                reading: Some("ギットハブアクションズ".to_string()),
            },
            WordEntry {
                target: "Docker".to_string(),
                reading: Some("ドッカー".to_string()),
            },
            WordEntry {
                target: "API".to_string(),
                reading: Some("エーピーアイ".to_string()),
            },
            WordEntry {
                target: "AI".to_string(),
                reading: Some("あい".to_string()),
            },
        ];
        TextFormatter::new(
            &[("えーぴーあい".to_string(), "API".to_string())],
            &words,
            80.0,
            true,
            true,
            true,
        )
    }

    #[test]
    fn strips_tags_and_normalizes_spaces() {
        let f = formatter();
        assert_eq!(
            f.format("<|ja|>こんにちは<|NEUTRAL|> <|Speech|><|withitn|> 世界"),
            "こんにちは世界"
        );
        assert_eq!(f.format("</s><unk> テスト"), "テスト");
        assert_eq!(f.format(""), "");
    }

    #[test]
    fn short_exact_keys_need_word_boundaries() {
        let words = vec![
            WordEntry {
                target: "tar".to_string(),
                reading: Some("ター".to_string()),
            },
            WordEntry {
                target: "Koa".to_string(),
                reading: Some("コア".to_string()),
            },
            WordEntry {
                target: "Loki".to_string(),
                reading: Some("ロキ".to_string()),
            },
            WordEntry {
                target: "Sass".to_string(),
                reading: Some("サス".to_string()),
            },
            WordEntry {
                target: "Docker".to_string(),
                reading: Some("ドッカー".to_string()),
            },
            WordEntry {
                target: "log".to_string(),
                reading: Some("ろぐ".to_string()),
            },
            WordEntry {
                target: "AI".to_string(),
                reading: Some("あい".to_string()),
            },
        ];
        let f = TextFormatter::new(&[], &words, 80.0, false, true, true);

        // より長いカタカナ語の一部には一致しない。
        assert_eq!(f.format("モニターを確認する"), "モニターを確認する");
        assert_eq!(f.format("コンピューターを使う"), "コンピューターを使う");
        assert_eq!(f.format("センターに問い合わせる"), "センターに問い合わせる");
        assert_eq!(f.format("パラメーターを変更する"), "パラメーターを変更する");
        assert_eq!(f.format("コアラを見た"), "コアラを見た");
        assert_eq!(f.format("リバースプロキシを置く"), "リバースプロキシを置く");
        assert_eq!(f.format("サステナブルな設計"), "サステナブルな設計");
        assert_eq!(f.format("ペガサス"), "ペガサス");

        // 語として独立していれば従来どおり置換する。
        assert_eq!(f.format("ターを展開する"), "tar を展開する");
        assert_eq!(f.format("コアを確認する"), "Koa を確認する");
        // 4 文字以上のキーは複合語でも置換する。
        assert_eq!(f.format("ドッカーコンテナ"), "Docker コンテナ");
        // 置換結果を再走査しない。
        assert_eq!(f.format("ターとドッカー"), "tar と Docker");

        // 短いひらがな読みは助詞が続けば置換し、長い語の途中では置換しない。
        assert_eq!(f.format("ろぐを確認する"), "log を確認する");
        assert_eq!(f.format("このろぐを見る"), "この log を見る");
        assert_eq!(f.format("あいさつをする"), "あいさつをする");
        assert_eq!(f.format("あい"), "AI");
    }

    #[test]
    fn exact_mode_does_not_rewrite_similar_words() {
        let words = vec![
            WordEntry {
                target: "SharePoint".to_string(),
                reading: Some("シェアポイント".to_string()),
            },
            WordEntry {
                target: "Datadog".to_string(),
                reading: Some("データドッグ".to_string()),
            },
            WordEntry {
                target: "Docker".to_string(),
                reading: Some("ドッカー".to_string()),
            },
            WordEntry {
                target: "GitHub Actions".to_string(),
                reading: Some("ギットハブアクションズ".to_string()),
            },
        ];
        let f = TextFormatter::new(&[], &words, 80.0, false, true, true);

        // 類似しているだけの語は書き換えない。
        assert_eq!(
            f.format("パワーポイントで資料を作る"),
            "パワーポイントで資料を作る"
        );
        assert_eq!(f.format("データベースに接続する"), "データベースに接続する");
        assert_eq!(
            f.format("ギッタハブアクションズを使う"),
            "ギッタハブアクションズを使う"
        );

        // 読みの完全一致は置換する。
        assert_eq!(f.format("シェアポイントを開く"), "SharePoint を開く");
        assert_eq!(f.format("データドッグを確認する"), "Datadog を確認する");
        assert_eq!(f.format("ドッカーを起動"), "Docker を起動");
    }

    #[test]
    fn fuzzy_replaces_long_reading_and_exact_replaces() {
        let f = formatter();
        assert_eq!(
            f.format("ギッタハブアクションズを使う"),
            "GitHub Actions を使う"
        );
        assert_eq!(f.format("エーピーアイで書く"), "API で書く");
        assert_eq!(f.format("えーぴーあい"), "API");
    }

    #[test]
    fn keeps_particles_and_short_entries_out() {
        let f = formatter();
        assert_eq!(f.format("ドッカーを起動"), "Docker を起動");
        // 読みが 4 文字未満はファジー対象外 (完全一致は対象)
        assert_eq!(f.format("あお"), "あお");
        assert_eq!(f.format("あい"), "AI");
    }

    /// 移植元の Python 実装が出した結果との一致を確認する。
    #[test]
    fn matches_reference_text_formatter() {
        let words = load_words(Path::new(WORDS_PATH));
        let config = crate::config::Config::default();
        let f = TextFormatter::new(
            &config.replacements,
            &words,
            config.fuzzy_threshold,
            true,
            true,
            true,
        );
        let cases = [
            (
                "<|ja|>こんにちは、世界。<|NEUTRAL|><|Speech|><|withitn|>",
                "こんにちは、世界。",
            ),
            ("GitHub Actions を 使う", "GitHub Actions を使う"),
            ("ギッタハブアクションズ を 使う", "GitHub Actions を使う"),
            (
                "ドッカーを起動して API を叩く",
                "Docker を起動して API を叩く",
            ),
            ("えーぴーあいとエーアイ", "API と AI"),
            ("Hello 世界", "Hello 世界"),
            ("テスト 　です", "テストです"),
            ("ＡＰＩ", "ＡＰＩ"),
            ("ギットハブアクションズ", "GitHub Actions"),
            ("<|en|>Hello, world!<|NEUTRAL|>", "Hello, world!"),
            ("エーピーアイ", "API"),
            ("ドッカ", "Docker"),
            ("あいさつ", "あいさつ"),
            ("あお", "あお"),
            ("えーあい", "AI"),
            ("じーぴーてぃー と えるえるえむ", "GPT と LLM"),
            ("APIを使う", "API を使う"),
            ("APIを使う テスト", "API を使うテスト"),
            ("<|zh|>你好<|HAPPY|><|BGM|>", "你好"),
            ("エーピーアイ。", "API。"),
            ("えーぴーあい、", "API、"),
            ("ギットハブ アクションズ", "GitHub Actions"),
            ("ぎっとハブ あくしょんず", "GitHub Actions"),
            ("コンテナでドッカーを動かす", "コンテナで Docker を動かす"),
            ("ＡＰＩ と GitHub Actions", "ＡＰＩ と GitHub Actions"),
            ("  <|s|>  ", ""),
            ("<|unk|>テスト</s>", "テスト"),
        ];
        for (input, expected) in cases {
            assert_eq!(f.format(input), expected, "input={input:?}");
        }
    }

    #[test]
    fn infers_readings_for_ui() {
        assert_eq!(infer_reading("Figma", &[]), "フィグマ");
        assert_eq!(infer_reading("ひらがな", &[]), "ヒラガナ");
        assert_eq!(infer_reading("  ", &[]), "");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "日本語 IME (IFELanguage) が必要"]
    fn ime_expands_kanji_in_recognized_text() {
        crate::ime::enable_real_ime_for_test();
        let words = vec![WordEntry {
            target: "感じ".to_string(),
            reading: Some("カンジ".to_string()),
        }];
        let f = TextFormatter::new(&[], &words, 80.0, true, true, true);
        // 認識結果の「漢字」を IME が カンジ と読むため、辞書の「感じ」に一致する。
        assert_eq!(f.format("漢字を書く"), "感じを書く");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "日本語 IME (IFELanguage) が必要"]
    fn infers_kanji_reading_with_ime() {
        crate::ime::enable_real_ime_for_test();
        assert_eq!(infer_reading("漢字", &[]), "カンジ");
        let words = vec![WordEntry {
            target: "漢字".to_string(),
            reading: None,
        }];
        let f = TextFormatter::new(&[], &words, 80.0, true, true, true);
        assert_eq!(f.format("かんじを書く"), "漢字を書く");
    }

    #[test]
    fn word_only_entries_generate_readings() {
        let words = vec![
            WordEntry {
                target: "Figma".to_string(),
                reading: None,
            },
            WordEntry {
                target: "Copilot".to_string(),
                reading: None,
            },
            WordEntry {
                target: "Notion".to_string(),
                reading: None,
            },
        ];
        let f = TextFormatter::new(&[], &words, 80.0, true, true, true);

        // 読みを入力しなくても、内蔵の読みでカタカナ表記から置換できる。
        assert_eq!(f.format("フィグマで作る"), "Figma で作る");
        assert_eq!(f.format("子パイロットに聞く"), "Copilot に聞く");
        assert_eq!(f.format("ノーションに書く"), "Notion に書く");
        // 普通の日本語は巻き込まない。
        assert_eq!(f.format("ランチは何にする？"), "ランチは何にする？");
    }

    #[test]
    fn mixed_script_phrases_match_full_readings() {
        let words = vec![WordEntry {
            target: "GitHub Copilot".to_string(),
            reading: Some("ギットハブコパイロット".to_string()),
        }];
        let f = TextFormatter::new(&[], &words, 80.0, true, true, true);

        // 英字トークンを読みへ開いてから、全体の読みと比較する。
        assert_eq!(f.format("GitHub 子パイロットで"), "GitHub Copilot で");
        assert_eq!(
            f.format("ギットハブコパイロットを使う"),
            "GitHub Copilot を使う"
        );
    }

    #[test]
    fn inline_word_editing_roundtrips() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("時刻")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("BAREVoiceJP-words-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir).expect("一時ディレクトリ");
        let path = dir.join("words.txt");
        fs::write(&path, "# keep\nGitHub : ギットハブ\n").expect("初期辞書");

        add_word(&path, "TypeScript", Some("たいぷすくりぷと")).expect("追加");
        assert!(add_word(&path, "TypeScript", Some("たいぷすくりぷと")).is_err());
        add_word(&path, "Figma", None).expect("単語だけ追加");
        assert!(add_word(&path, "Figma", None).is_err());
        let entries = load_words(&path);
        assert!(entries.iter().any(|entry| {
            entry.target() == "TypeScript" && entry.reading() == Some("たいぷすくりぷと")
        }));
        assert!(
            entries
                .iter()
                .any(|entry| { entry.target() == "Figma" && entry.reading().is_none() })
        );
        assert_eq!(remove_word(&path, "Figma", None).expect("単語だけ削除"), 1);

        assert_eq!(
            remove_word(&path, "TypeScript", Some("たいぷすくりぷと")).expect("削除"),
            1
        );
        let text = fs::read_to_string(&path).expect("辞書を読む");
        assert!(text.contains("# keep"));
        assert!(!text.contains("TypeScript"));
        assert_eq!(
            remove_word(&path, "TypeScript", Some("たいぷすくりぷと")).expect("再削除"),
            0
        );
        fs::remove_dir_all(&dir).expect("一時ディレクトリを削除");
    }

    #[test]
    fn cached_ime_formatting_skips_lookup_misses() {
        let words = vec![WordEntry {
            target: "感じ".to_string(),
            reading: Some("カンジ".to_string()),
        }];
        let f = TextFormatter::new(&[], &words, 80.0, true, true, true);
        let before = crate::ime::counters();
        let _ = f.format_cached_ime("龘龘");
        let after_preview = crate::ime::counters();
        assert_eq!(after_preview.misses - before.misses, 0);
        assert_eq!(after_preview.skipped - before.skipped, 1);

        let _ = f.format("龘龘");
        let after_final = crate::ime::counters();
        assert_eq!(after_final.misses - after_preview.misses, 1);
        assert_eq!(after_final.skipped - after_preview.skipped, 0);
    }

    #[test]
    fn edit_scratch_ratio_matches_strsim_on_char_slices() {
        let mut scratch = EditScratch::default();
        for (left, right) in [
            ("かな", "カナ"),
            ("きょうは", "きようは"),
            ("ぎっとはぶ", "きっとはぶ"),
            ("abc", "acb"),
            ("日本語", "日本語入力"),
            ("", "abc"),
        ] {
            let left: Vec<char> = left.chars().collect();
            let right: Vec<char> = right.chars().collect();
            let expected = if left.is_empty() || right.is_empty() {
                0.0
            } else {
                let left_string: String = left.iter().collect();
                let right_string: String = right.iter().collect();
                let distance = strsim::levenshtein(&left_string, &right_string) as f64;
                100.0 * (1.0 - distance / (left.len() + right.len()) as f64)
            };
            let actual = scratch.ratio(&left, &right);
            assert!(
                (actual - expected).abs() < 1e-9,
                "{left:?} vs {right:?}: {actual} != {expected}"
            );
        }
    }

    #[test]
    fn pruned_partial_alignment_matches_full_scan() {
        let mut scratch = EditScratch::default();
        for reading in ["ぎっとはぶ", "たいぷすくりぷと", "かな"] {
            let reading: Vec<char> = reading.chars().collect();
            for text in [
                "きょうはぎっとはぶをひらいた",
                "たいぷすくりぷとではなす",
                "かなだのきょう",
                "あいうえお",
            ] {
                let text: Vec<char> = text.chars().collect();
                let actual = partial_ratio_alignment(&reading, &text, &mut scratch);
                let mut best: Option<(f64, usize, usize)> = None;
                let min_len = reading.len().saturating_sub(FUZZY_LENGTH_SLACK).max(1);
                let max_len = (reading.len() + FUZZY_LENGTH_SLACK).min(text.len());
                for window_len in min_len..=max_len {
                    for start in 0..=text.len() - window_len {
                        let windows = &text[start..start + window_len];
                        let score = scratch.ratio(&reading, windows);
                        if best.is_none_or(|(best_score, _, _)| score > best_score) {
                            best = Some((score, start, start + window_len));
                        }
                    }
                }
                assert_eq!(actual, best);
            }
        }
    }
}
