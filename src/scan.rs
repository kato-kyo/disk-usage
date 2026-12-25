//! 方式の選択と、結果の組み立て
use crate::model::*;
use crate::win::{self, Media};
use crate::{mft, walk};
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// `skip_small` のとき開かない、細かいファイルが集まりやすいフォルダ
pub const SMALL_FILE_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    ".svn",
    ".hg",
    "__pycache__",
    ".venv",
    "venv",
    "site-packages",
    ".pnpm-store",
    ".gradle",
    ".cache",
    "winsxs",
    "servicing",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// 可能なら MFT、だめなら列挙
    Auto,
    Mft,
    Walk,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub mode: Mode,
    /// これ未満のファイルは名前を保持せず、フォルダごとの合計にまとめる
    pub keep_min: u64,
    /// サブフォルダを開かず、直下だけを調べる
    pub shallow: bool,
    pub skip_small: bool,
    /// 同じフォルダでこの件数を読み、平均が `dense_avg` 未満なら打ち切る
    pub dense_count: u64,
    pub dense_avg: u64,
    /// サブフォルダがこの数以上なら一部だけ調べ、どれも細かければ残りを開かない
    pub dense_dirs: usize,
    pub exclude: Vec<String>,
    pub threads: Option<usize>,
    /// フォルダを MFT の並び順で訪ねる。既定は SSD 以外で有効
    pub id_order: Option<bool>,
    pub full_speed: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            mode: Mode::Auto,
            keep_min: 1 << 20,
            shallow: false,
            skip_small: false,
            dense_count: 2000,
            dense_avg: 64 << 10,
            dense_dirs: 256,
            id_order: None,
            exclude: vec![],
            threads: None,
            full_speed: false,
        }
    }
}

impl Options {
    pub fn exclude_names(&self) -> HashSet<String> {
        let mut s: HashSet<String> = self
            .exclude
            .iter()
            .map(|x| x.trim().to_lowercase())
            .filter(|x| !x.is_empty())
            .collect();
        if self.skip_small {
            s.extend(SMALL_FILE_DIRS.iter().map(|x| x.to_string()));
        }
        s
    }
}

#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    pub bytes: AtomicU64,
    /// MFT 方式の進み具合（千分率）
    pub permille: AtomicU64,
    pub cancel: AtomicBool,
    current: Mutex<String>,
}

impl Progress {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Relaxed)
    }
    pub fn set_current(&self, p: &str) {
        // 表示用なので、混み合っているときは諦める
        if let Ok(mut c) = self.current.try_lock() {
            c.clear();
            c.push_str(p);
        }
    }
    /// 低優先度のスレッドがロックを持ったまま止まることがあるため、待たずに諦める
    pub fn read_current(&self, out: &mut String) {
        if let Ok(c) = self.current.try_lock() {
            out.clone_from(&c);
        }
    }
}

pub fn run(input: &str, opt: &Options, prog: &Progress) -> Result<Scan, String> {
    let root = win::normalize(input)?;
    if win::is_network(&root) {
        return Err(format!("{root} はネットワーク上の場所のため、対象外です"));
    }
    let start = Instant::now();
    let letter = root
        .as_bytes()
        .get(1)
        .filter(|&&b| b == b':')
        .map(|_| root.as_bytes()[0] as char);
    let whole = win::drive_root(&root);
    let drive = letter.and_then(win::drive);
    let ntfs = drive.as_ref().is_some_and(|d| d.fs == "NTFS");

    let can_mft = !opt.shallow && whole.is_some() && ntfs && win::is_admin();
    if opt.mode == Mode::Mft && !can_mft {
        return Err("MFT 方式には、NTFS ドライブ全体の指定（例: D:）と管理者権限が必要です。直下のみの調査には使えません".into());
    }
    let mut out = None;
    let mut note = None;
    if can_mft && opt.mode != Mode::Walk {
        match mft::scan(whole.unwrap(), opt, prog) {
            Ok(o) => out = Some((o, "mft")),
            Err(e) if opt.mode == Mode::Mft || prog.cancelled() => return Err(e),
            Err(e) => {
                note = Some(format!(
                    "MFT 方式を使えず、フォルダの列挙に切り替えました: {e}"
                ));
                prog.files.store(0, Relaxed);
                prog.permille.store(0, Relaxed);
            }
        }
    }
    let (out, method) = match out {
        Some(o) => o,
        None => {
            let auto = match drive.as_ref().map(|d| d.media) {
                Some(Media::Ssd) => std::thread::available_parallelism()
                    .map_or(4, |n| n.get())
                    .min(8),
                Some(Media::Hdd) => 1,
                _ => 2,
            };
            let ssd = drive.as_ref().is_some_and(|d| d.media == Media::Ssd);
            let id_order = opt.id_order.unwrap_or(!ssd);
            let threads = opt.threads.unwrap_or(auto).clamp(1, 64);
            (
                walk::scan(&root, threads, ntfs, id_order, opt, prog)?,
                "walk",
            )
        }
    };
    if prog.cancelled() {
        return Err("中止しました".into());
    }
    let mut issues = out.issues;
    issues.sort_by(|a, b| a.path.cmp(&b.path));
    let dups = out.links.len() as u64;
    let (mut nodes, keys) = flatten_keys(out.root);
    let links = crate::links::apply(&mut nodes, &keys, out.links);
    Ok(Scan {
        root,
        method: method.into(),
        unix_time: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        elapsed_ms: start.elapsed().as_millis() as u64,
        keep_min: opt.keep_min,
        volume_used: whole
            .filter(|_| !opt.shallow)
            .and(drive)
            .map(|d| d.total - d.free),
        hardlink_dups: dups,
        links: Some(links),
        shallow: opt.shallow,
        note,
        exts: ext_vec(out.exts),
        issues,
        nodes,
    })
}
