//! 発話中の仮テキストと LocalAgreement。
//!
//! 未確定区間を 180〜200ms ごとに再推論すると、末尾の数トークンは推論の
//! たびに揺れる。直近 2 回の結果で「先頭から一致している部分」だけを
//! 確定として扱い、残りを仮テキストとして分離する。
//!
//! ここは UI にも C API にも依存しない純粋な文字列処理だけを持つ。
//! オーバーレイは [`PreviewSnapshot`] の内容を単色の白で描く。

/// 1 回のプレビュー更新で表示する内容。
///
/// `committed` は直近 2 回の推論で先頭から一致した部分、`tentative` は
/// 最新の推論のうち一致しなかった末尾。VAD で確定済みのフレーズは
/// 呼び出し側が `committed` の前に連結する。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PreviewSnapshot {
    /// 確定色で描く部分。直近 2 回で一致した先頭。
    pub(crate) committed: String,
    /// 仮色で描く部分。最新推論の末尾。
    pub(crate) tentative: String,
}

impl PreviewSnapshot {
    /// 空のスナップショットか。
    pub(crate) fn is_empty(&self) -> bool {
        self.committed.is_empty() && self.tentative.is_empty()
    }
}

/// 直近 2 回の推論結果から確定部分を求める。
///
/// 初回は比較対象が無いため、全文が仮テキストになる。2 回目以降は
/// 前回と今回の最長共通接頭辞を確定とし、そこから後ろを仮とする。
/// モデルが前回より短い・途中で書き換えた場合は、確定部分もその分だけ
/// 巻き戻る (表示と推論結果の食い違いを残さない)。
#[derive(Debug, Default)]
pub(crate) struct LocalAgreement {
    previous: String,
    committed_chars: usize,
}

impl LocalAgreement {
    /// 区間の切れ目 (VAD の無音確定・強制確定) で状態を捨てる。
    pub(crate) fn reset(&mut self) {
        self.previous.clear();
        self.committed_chars = 0;
    }

    /// 最新の推論結果を取り込み、確定・仮へ分割する。
    pub(crate) fn update(&mut self, hypothesis: &str) -> PreviewSnapshot {
        if hypothesis.is_empty() {
            self.reset();
            return PreviewSnapshot::default();
        }

        let agreed = common_prefix_chars(&self.previous, hypothesis);
        // 確定位置は今回の仮説の範囲内に収める。
        self.committed_chars = agreed.min(hypothesis.chars().count());
        let split = char_boundary(hypothesis, self.committed_chars);

        let snapshot = PreviewSnapshot {
            committed: hypothesis[..split].to_string(),
            tentative: hypothesis[split..].to_string(),
        };

        self.previous.clear();
        self.previous.push_str(hypothesis);
        snapshot
    }
}

/// 2 つの文字列の最長共通接頭辞を文字数で返す。
fn common_prefix_chars(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(a, b)| a == b).count()
}

/// 文字数 `chars` に対応するバイト位置を返す。
fn char_boundary(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_hypothesis_is_all_tentative() {
        let mut agreement = LocalAgreement::default();
        let snapshot = agreement.update("こんにちは");
        assert_eq!(snapshot.committed, "");
        assert_eq!(snapshot.tentative, "こんにちは");
    }

    #[test]
    fn commits_the_common_prefix_of_the_last_two() {
        let mut agreement = LocalAgreement::default();
        agreement.update("今日はいい天気");
        let snapshot = agreement.update("今日はいい天気ですね");
        assert_eq!(snapshot.committed, "今日はいい天気");
        assert_eq!(snapshot.tentative, "ですね");
    }

    #[test]
    fn identical_hypotheses_commit_everything() {
        let mut agreement = LocalAgreement::default();
        agreement.update("テスト");
        let snapshot = agreement.update("テスト");
        assert_eq!(snapshot.committed, "テスト");
        assert_eq!(snapshot.tentative, "");
    }

    #[test]
    fn divergence_rolls_back_the_committed_part() {
        let mut agreement = LocalAgreement::default();
        agreement.update("東京都");
        let first = agreement.update("東京都庁");
        assert_eq!(first.committed, "東京都");
        assert_eq!(first.tentative, "庁");

        let second = agreement.update("東京タワー");
        assert_eq!(second.committed, "東京");
        assert_eq!(second.tentative, "タワー");
    }

    #[test]
    fn handles_multibyte_boundaries() {
        let mut agreement = LocalAgreement::default();
        agreement.update("あいうえお");
        let snapshot = agreement.update("あいうかき");
        assert_eq!(snapshot.committed, "あいう");
        assert_eq!(snapshot.tentative, "かき");
        assert!(!snapshot.is_empty());
    }

    #[test]
    fn reset_starts_a_new_segment() {
        let mut agreement = LocalAgreement::default();
        agreement.update("最初");
        agreement.update("最初です");
        agreement.reset();
        let snapshot = agreement.update("次の文");
        assert_eq!(snapshot.committed, "");
        assert_eq!(snapshot.tentative, "次の文");
    }

    #[test]
    fn empty_hypothesis_clears_state() {
        let mut agreement = LocalAgreement::default();
        agreement.update("なにか");
        let snapshot = agreement.update("");
        assert_eq!(snapshot, PreviewSnapshot::default());
    }
}
