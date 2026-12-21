//! 自動辞書 (`auto_corrections.json`) の読み書き。
//!
//! 純粋ロジック (`auto_dict.rs`) からファイル I/O を分離し、壊れたファイルや
//! 書き込み途中のクラッシュで既存データを失わないよう原子的に保存する。

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::auto_dict::{AutoDictionary, AutoPair, PendingEntry};

/// 自動辞書の保存先 (カレントディレクトリ = データルート基準)。
pub(crate) const AUTO_CORRECTIONS_PATH: &str = "auto_corrections.json";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct AutoCorrectionsFile {
    entries: Vec<AutoPair>,
    pending: Vec<PendingEntry>,
    blocked: Vec<AutoPair>,
}

/// ファイルから読み込む。存在しない・壊れている場合は空として扱う。
pub(crate) fn load(path: &Path) -> AutoDictionary {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(exc) if exc.kind() == std::io::ErrorKind::NotFound => {
            return AutoDictionary::default();
        }
        Err(exc) => {
            crate::warn!("自動辞書を読み込めません ({}): {exc}", path.display());
            return AutoDictionary::default();
        }
    };
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    match serde_json::from_slice::<AutoCorrectionsFile>(bytes) {
        Ok(file) => AutoDictionary::from_parts(file.entries, file.pending, file.blocked),
        Err(exc) => {
            crate::warn!("自動辞書を解釈できません ({}): {exc}", path.display());
            AutoDictionary::default()
        }
    }
}

/// 原子的に保存する。未変更の場合は呼び出し側が呼ばない。
pub(crate) fn save(path: &Path, dictionary: &AutoDictionary) -> Result<(), String> {
    let file = AutoCorrectionsFile {
        entries: dictionary.entries(),
        pending: dictionary.pending_snapshot(),
        blocked: dictionary.blocked_snapshot(),
    };
    let mut bytes = serde_json::to_vec_pretty(&file)
        .map_err(|exc| format!("自動辞書を JSON に変換できません: {exc}"))?;
    bytes.push(b'\n');
    crate::atomic_file::write(path, &bytes)
        .map_err(|exc| format!("自動辞書を保存できません ({}): {exc}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("時刻")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "barevoicejp-auto-store-{name}-{}-{unique}.json",
            std::process::id()
        ))
    }

    #[test]
    fn roundtrips_with_entries_pending_and_blocked() {
        let path = temp_path("roundtrip");
        let mut dictionary = AutoDictionary::default();
        let manual = HashSet::new();
        for _ in 0..2 {
            dictionary.observe("構成", "校正", &manual);
        }
        dictionary.observe("雨", "飴", &manual);
        assert!(dictionary.remove("構成", "校正"));
        save(&path, &dictionary).expect("保存");
        let loaded = load(&path);
        assert!(loaded.entries().is_empty());
        assert_eq!(loaded.pending_snapshot().len(), 1);
        assert_eq!(loaded.blocked_snapshot().len(), 1);
        assert_eq!(loaded.blocked_snapshot()[0].from, "構成");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn missing_or_corrupt_file_starts_empty() {
        let path = temp_path("corrupt");
        assert!(load(&path).entries().is_empty());
        fs::write(&path, "{not json").expect("書き込み");
        let loaded = load(&path);
        assert!(loaded.entries().is_empty());
        assert!(loaded.pending_snapshot().is_empty());
        assert!(loaded.blocked_snapshot().is_empty());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn load_promotes_pending_count_at_threshold_and_skips_blocked() {
        let path = temp_path("sanitize");
        fs::write(
            &path,
            r#"{
                "entries": [
                    {"from": "雨", "to": "飴"},
                    {"from": "雨", "to": "飴"}
                ],
                "pending": [
                    {"from": "構成", "to": "校正", "count": 2},
                    {"from": "今日", "to": "本日", "count": 1}
                ],
                "blocked": [
                    {"from": "今日", "to": "本日"}
                ]
            }"#,
        )
        .expect("書き込み");
        let loaded = load(&path);
        let entries = loaded.entries();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|pair| pair.from == "雨"));
        assert!(entries.iter().any(|pair| pair.from == "構成"));
        assert!(loaded.pending_snapshot().is_empty());
        assert_eq!(loaded.blocked_snapshot().len(), 1);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn save_uses_atomic_write_without_leaving_temp_files() {
        let path = temp_path("atomic");
        let dictionary = AutoDictionary::default();
        save(&path, &dictionary).expect("保存");
        assert!(path.is_file());
        let dir = path.parent().expect("親ディレクトリ");
        let stem = path.file_name().expect("ファイル名").to_string_lossy();
        let leftovers: Vec<_> = fs::read_dir(dir)
            .expect("一覧")
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.starts_with(&*stem) && name.contains(".tmp.")
            })
            .collect();
        assert!(leftovers.is_empty(), "一時ファイルが残っています");
        let _ = fs::remove_file(path);
    }
}
