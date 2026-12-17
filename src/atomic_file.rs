//! 同一ディレクトリ内の一意な一時ファイル経由で書き換える。
//!
//! 書き込み途中のクラッシュや、別スレッドによる同じ一時ファイルの
//! 上書きで既存データを壊さないようにする。

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| OsString::from("data"));
    name.push(format!(
        ".tmp.{}.{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed) + 1
    ));
    path.with_file_name(name)
}

/// `path` を `bytes` でアトミックに置き換える。
pub(crate) fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let temp = temp_path(path);
    let write_result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(exc) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(exc);
    }
    if let Err(exc) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(exc);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("時刻")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "barevoicejp-atomic-{label}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("一時ディレクトリ");
        dir
    }

    #[test]
    fn temp_paths_are_unique_and_stay_in_the_same_directory() {
        let dir = temp_dir("paths");
        let target = dir.join("history.json");
        let first = temp_path(&target);
        let second = temp_path(&target);
        assert_eq!(first.parent(), target.parent());
        assert_eq!(second.parent(), target.parent());
        assert_ne!(first, second);
        assert_ne!(first, target);
        fs::remove_dir_all(dir).expect("後片付け");
    }

    #[test]
    fn replaces_existing_content_without_leaving_temp_files() {
        let dir = temp_dir("replace");
        let target = dir.join("history.json");
        fs::write(&target, b"old").expect("初期内容");
        write(&target, b"new").expect("置換");
        assert_eq!(fs::read(&target).expect("読み取り"), b"new");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .expect("一覧")
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "一時ファイルが残っています");
        fs::remove_dir_all(dir).expect("後片付け");
    }
}
