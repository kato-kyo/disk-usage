//! フォルダを順に列挙する方式。権限もファイルシステムも選ばない。
use crate::links::RawLink;
use crate::model::*;
use crate::scan::{Options, Progress};
use crate::win;
use rayon::prelude::*;
use std::collections::hash_map::Entry as Slot;
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;

const SHARDS: usize = 64;
const BUF: usize = 64 * 1024;
/// 小さなフォルダの集まりかを判断するために調べる数
const PROBE: usize = 16;
/// リパースタグのうち、別の場所を指すもの（リンク類）に立つビット
pub const NAME_SURROGATE: u32 = 0x2000_0000;

thread_local! {
    /// フォルダごとに確保し直すと、確保とゼロ埋めが無視できない時間になる
    static BUFFER: std::cell::RefCell<Vec<u64>> = std::cell::RefCell::new(vec![0; BUF / 8]);
}

/// ファイル番号から、容量を計上したフォルダの番号と、512 バイト単位の占有量を引く
type Seen = HashMap<i64, (u32, u32)>;

struct Ctx<'a> {
    opt: &'a Options,
    prog: &'a Progress,
    exclude: HashSet<String>,
    /// NTFS のときだけ使う、数え終えたファイル番号
    seen: Option<Vec<Mutex<Seen>>>,
    links: Mutex<Vec<RawLink>>,
    /// 最後に割り当てたフォルダの番号
    keys: AtomicU32,
    exts: Vec<Mutex<ExtMap>>,
    issues: Mutex<Vec<Issue>>,
    id_order: bool,
}

pub struct Output {
    pub root: Raw,
    pub exts: ExtMap,
    pub issues: Vec<Issue>,
    pub links: Vec<RawLink>,
}

pub fn scan(
    root: &str,
    threads: usize,
    ntfs: bool,
    id_order: bool,
    opt: &Options,
    prog: &Progress,
) -> Result<Output, String> {
    let ctx = Ctx {
        opt,
        prog,
        exclude: opt.exclude_names(),
        seen: ntfs.then(|| (0..SHARDS).map(|_| Mutex::default()).collect()),
        exts: (0..threads).map(|_| Mutex::default()).collect(),
        issues: Mutex::default(),
        links: Mutex::default(),
        keys: AtomicU32::new(0),
        id_order: ntfs && id_order,
    };
    let slow = !opt.full_speed;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(32 << 20)
        .start_handler(move |_| {
            if slow {
                win::background_thread()
            }
        })
        .build()
        .map_err(|e| e.to_string())?;
    let mut raw = pool.install(|| {
        // ルート自体がリンクのときは、利用者が指定した場所なのでたどる
        visit(&ctx, root, "", true).map_err(|e| format!("{root} を開けません: {e}"))
    })?;
    raw.name = root.into();
    let mut exts = ExtMap::new();
    for m in ctx.exts {
        for (k, v) in m.into_inner().unwrap() {
            let e = exts.entry(k).or_default();
            e.0 += v.0;
            e.1 += v.1;
            e.2 += v.2;
        }
    }
    Ok(Output {
        root: raw,
        exts,
        issues: ctx.issues.into_inner().unwrap(),
        links: ctx.links.into_inner().unwrap(),
    })
}

struct Entry {
    name: String,
    size: u64,
    alloc: u64,
    attrs: u32,
    tag: u32,
    id: i64,
}

fn rd<const N: usize>(b: &[u8], at: usize) -> [u8; N] {
    b[at..at + N].try_into().unwrap()
}

/// 列挙結果を 1 件ずつ渡す。`f` が false を返したら打ち切る
fn list(path: &str, root: bool, mut f: impl FnMut(Entry) -> bool) -> io::Result<()> {
    // リパースポイントとして開くと、OneDrive のフォルダを列挙してもダウンロードが走らない
    let flags = FILE_FLAG_BACKUP_SEMANTICS
        | if root {
            0
        } else {
            FILE_FLAG_OPEN_REPARSE_POINT
        };
    let h = win::open(
        &win::wide(&win::verbatim(path)),
        FILE_LIST_DIRECTORY | SYNCHRONIZE,
        flags,
    )?;
    BUFFER.with_borrow_mut(|buf| list_with(&h, buf, &mut f))
}

fn list_with(
    h: &win::Handle,
    buf: &mut [u64],
    f: &mut impl FnMut(Entry) -> bool,
) -> io::Result<()> {
    // FileId を返せないファイルシステムでは、番号なしの形式に切り替える
    let mut class = FileIdBothDirectoryInfo;
    let mut first = true;
    loop {
        let ok =
            unsafe { GetFileInformationByHandleEx(h.0, class, buf.as_mut_ptr() as _, BUF as u32) };
        if ok == 0 {
            let e = io::Error::last_os_error();
            match e.raw_os_error().unwrap_or(0) as u32 {
                ERROR_NO_MORE_FILES => return Ok(()),
                ERROR_FILE_NOT_FOUND if first => return Ok(()),
                ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED | ERROR_INVALID_LEVEL
                    if first && class == FileIdBothDirectoryInfo =>
                {
                    class = FileFullDirectoryInfo;
                    continue;
                }
                _ => return Err(e),
            }
        }
        first = false;
        let b = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, BUF) };
        let mut at = 0;
        loop {
            // 両形式とも EaSize までの配置は同じ
            let e = &b[at..];
            let next = u32::from_le_bytes(rd(e, 0)) as usize;
            let len = u32::from_le_bytes(rd(e, 60)) as usize;
            let (id, name_at) = if class == FileIdBothDirectoryInfo {
                (i64::from_le_bytes(rd(e, 96)), 104)
            } else {
                (0, 68)
            };
            let name: Vec<u16> = e[name_at..name_at + len]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            if name != [46] && name != [46, 46] {
                let entry = Entry {
                    name: String::from_utf16_lossy(&name),
                    size: u64::from_le_bytes(rd(e, 40)),
                    alloc: u64::from_le_bytes(rd(e, 48)),
                    attrs: u32::from_le_bytes(rd(e, 56)),
                    tag: u32::from_le_bytes(rd(e, 64)),
                    id,
                };
                if !f(entry) {
                    return Ok(());
                }
            }
            if next == 0 {
                break;
            }
            at += next;
        }
    }
}

fn visit(ctx: &Ctx, path: &str, name: &str, root: bool) -> io::Result<Raw> {
    let mut node = Raw::dir(name);
    let mut subdirs: Vec<(i64, String)> = vec![];
    let mut files: Vec<(String, u64, u64)> = vec![];
    let mut links = vec![];
    let key = ctx.keys.fetch_add(1, Relaxed) + 1;
    node.key = key;
    let (mut seen_files, mut seen_bytes, mut dense) = (0u64, 0u64, false);

    let result = list(path, root, |e| {
        if ctx.prog.cancelled() {
            return false;
        }
        let link = e.attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 && e.tag & NAME_SURROGATE != 0;
        if e.attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
            if link {
                node.children.push(Raw {
                    name: e.name.into(),
                    flags: DIR | LINK,
                    ..Default::default()
                });
            } else {
                subdirs.push((e.id, e.name));
            }
            return true;
        }
        seen_files += 1;
        seen_bytes += e.size;
        let counted = match &ctx.seen {
            Some(s) if e.id != 0 => {
                let mut m = s[(e.id as u64 % SHARDS as u64) as usize].lock().unwrap();
                match m.entry(e.id) {
                    Slot::Occupied(o) => Some(*o.get()),
                    Slot::Vacant(v) => {
                        v.insert((key, (e.alloc / 512) as u32));
                        None
                    }
                }
            }
            _ => None,
        };
        if let Some((counted, units)) = counted {
            links.push(RawLink {
                file: e.id as u64,
                counted,
                other: key,
                alloc: units as u64 * 512,
            });
        } else {
            files.push((e.name, e.size, e.alloc));
        }
        dense = ctx.opt.skip_small
            && seen_files >= ctx.opt.dense_count
            && seen_bytes / seen_files < ctx.opt.dense_avg;
        !dense
    });

    if !links.is_empty() {
        ctx.links.lock().unwrap().append(&mut links);
    }
    let issue = |path: String, kind, detail: String| {
        ctx.issues
            .lock()
            .unwrap()
            .push(Issue { path, kind, detail })
    };
    if let Err(e) = result {
        if root {
            return Err(e);
        }
        node.flags |= ERROR;
        issue(path.into(), IssueKind::Unreadable, e.to_string());
    }
    if dense {
        node.flags |= SKIPPED;
        issue(
            path.into(),
            IssueKind::SkippedDense,
            format!("{} 件まで読んで中断", commas(seen_files)),
        );
    }

    {
        let mut m = ctx.exts[rayon::current_thread_index().unwrap_or(0)]
            .lock()
            .unwrap();
        for (n, size, alloc) in &files {
            add_ext(&mut m, n, *size, *alloc);
            node.add_file(n, *size, *alloc, ctx.opt.keep_min);
        }
    }
    ctx.prog.dirs.fetch_add(1, Relaxed);
    ctx.prog.files.fetch_add(files.len() as u64, Relaxed);
    ctx.prog
        .bytes
        .fetch_add(files.iter().map(|f| f.2).sum(), Relaxed);
    ctx.prog.set_current(path);
    drop(files);

    let base = if path.ends_with('\\') {
        path.to_string()
    } else {
        format!("{path}\\")
    };
    if ctx.opt.shallow {
        node.children.extend(subdirs.into_iter().map(|d| Raw {
            name: d.1.into(),
            flags: DIR | UNSCANNED,
            ..Default::default()
        }));
        node.finish();
        return Ok(node);
    }
    if ctx.id_order {
        // 下位 48 ビットは MFT のレコード番号。並びの近いものから読み、シークを減らす
        subdirs.sort_unstable_by_key(|d| d.0 & 0xFFFF_FFFF_FFFF);
    }
    let go = |n: &str| {
        let p = format!("{base}{n}");
        if ctx.exclude.contains(&n.to_lowercase()) {
            issue(p, IssueKind::SkippedName, String::new());
            return Raw {
                name: n.into(),
                flags: DIR | SKIPPED,
                ..Default::default()
            };
        }
        if ctx.prog.cancelled() {
            return Raw::dir(n);
        }
        visit(ctx, &p, n, false).expect("root 以外は Err を返さない")
    };
    if ctx.opt.skip_small && subdirs.len() >= ctx.opt.dense_dirs.max(PROBE) {
        // 小さなフォルダが大量に並ぶ場所は、開く回数そのものが負荷になる。
        // 偏らないよう等間隔に選んで調べ、どれも細かければ残りを開かない
        let step = subdirs.len() / PROBE;
        let mut probe = vec![];
        let mut rest = vec![];
        for (i, d) in subdirs.into_iter().enumerate() {
            if i % step == 0 && probe.len() < PROBE {
                probe.push(d)
            } else {
                rest.push(d)
            }
        }
        let probed: Vec<Raw> = probe.par_iter().map(|d| go(&d.1)).collect();
        let (files, size) = probed
            .iter()
            .fold((0, 0), |a, r| (a.0 + r.files, a.1 + r.size));
        let tiny =
            files > 0 && size / files < ctx.opt.dense_avg && !probed.iter().any(has_kept_file);
        node.children.extend(probed);
        subdirs = rest;
        if tiny {
            node.flags |= SKIPPED;
            let detail = format!(
                "サブフォルダ {} 個を開かずに中断",
                commas(subdirs.len() as u64)
            );
            issue(path.into(), IssueKind::SkippedDense, detail);
            subdirs.clear();
        }
    }
    let dirs: Vec<Raw> = subdirs.par_iter().map(|d| go(&d.1)).collect();
    node.children.extend(dirs);
    node.finish();
    Ok(node)
}

/// 個別に記録する大きさのファイルを含むか
fn has_kept_file(r: &Raw) -> bool {
    r.flags & DIR == 0 || r.children.iter().any(has_kept_file)
}
