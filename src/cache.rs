//! 前回のスキャン結果の保管。調べた場所ごとに 1 ファイルを上書きする。
//! フォルダ名やファイル名が並ぶため、本人しか開けないように暗号化する
use crate::model::Scan;
use crate::win;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// これを超えたら、古い結果から捨てる
const KEEP: usize = 20;

pub fn dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| Path::new(&d).join("disk-usage"))
}

fn file(dir: &Path, root: &str) -> PathBuf {
    let root = root.to_lowercase();
    // 記号を置き換えると別の場所と同名になりうるので、ハッシュ (FNV-1a) を添える
    let hash = root.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    });
    let name: String = root
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(24)
        .collect();
    dir.join(format!("{name}-{hash:016x}.bin"))
}

/// 「保存しない」設定の目印
fn off_mark(dir: &Path) -> PathBuf {
    dir.join("store.off")
}

pub fn enabled(dir: &Path) -> bool {
    !off_mark(dir).exists()
}

pub fn set_enabled(dir: &Path, on: bool) -> std::io::Result<()> {
    if on {
        match std::fs::remove_file(off_mark(dir)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        std::fs::create_dir_all(dir)?;
        std::fs::write(off_mark(dir), b"")
    }
}

/// 保存した結果をすべて消し、消した数を返す。設定は残す
pub fn clear(dir: &Path) -> std::io::Result<usize> {
    let mut n = 0;
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        r => r?,
    };
    for e in entries {
        let p = e?.path();
        // json は暗号化を入れる前の形式、tmp は書きかけ
        let ours = p
            .extension()
            .is_some_and(|x| x == "bin" || x == "json" || x == "tmp");
        if ours && p.is_file() {
            std::fs::remove_file(p)?;
            n += 1;
        }
    }
    Ok(n)
}

fn read(path: &Path) -> Option<Scan> {
    let b = win::unprotect(&std::fs::read(path).ok()?).ok()?;
    Scan::from_bytes(&b).ok()
}

/// 新しい順
fn list(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "bin"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    v.sort_by(|a, b| b.cmp(a));
    v.into_iter().map(|x| x.1).collect()
}

/// 「保存しない」設定のときは何もしない
pub fn store(dir: &Path, s: &Scan) -> Result<(), String> {
    if !enabled(dir) {
        return Ok(());
    }
    let plain = serde_json::to_vec(s).map_err(|e| e.to_string())?;
    let data = win::protect(&plain).map_err(|e| format!("暗号化に失敗: {e}"))?;
    drop(plain);
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let to = file(dir, &s.root);
    // 書きかけで終わっても前回の結果を壊さないよう、別名で書いてから置き換える
    let tmp = to.with_extension(format!("{}.tmp", std::process::id()));
    let done = std::fs::write(&tmp, data)
        .and_then(|_| std::fs::rename(&tmp, &to))
        .map_err(|e| e.to_string());
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    for old in list(dir).into_iter().skip(KEEP) {
        let _ = std::fs::remove_file(old);
    }
    done
}

/// 指定した場所の前回の結果。なければ None
pub fn load(dir: &Path, path: &str) -> Option<Scan> {
    let root = win::normalize(path).ok()?;
    let s = read(&file(dir, &root))?;
    (s.root.to_lowercase() == root.to_lowercase()).then_some(s)
}

pub fn latest(dir: &Path) -> Option<Scan> {
    list(dir).iter().find_map(|p| read(p))
}

/// 例: 「2026/12/25 09:43 のデータ（2 時間前）」
pub fn taken_at(s: &Scan) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!(
        "{} のデータ（{}）",
        win::local_time(s.unix_time),
        ago(now.saturating_sub(s.unix_time))
    )
}

fn ago(sec: u64) -> String {
    match sec {
        0..60 => "たった今".into(),
        60..3600 => format!("{} 分前", sec / 60),
        3600..172_800 => format!("{} 時間前", sec / 3600),
        _ => format!("{} 日前", sec / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age() {
        assert_eq!(ago(5), "たった今");
        assert_eq!(ago(3599), "59 分前");
        assert_eq!(ago(7200), "2 時間前");
        assert_eq!(ago(3 * 86_400), "3 日前");
    }
}
