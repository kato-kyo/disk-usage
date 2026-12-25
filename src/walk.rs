//! フォルダを順に列挙する方式。権限もファイルシステムも選ばない。
use crate::model::*;
use crate::scan::{Options, Progress};
use crate::win;
use rayon::prelude::*;
use std::collections::HashSet;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;

const SHARDS: usize = 64;
const BUF: usize = 64 * 1024;
/// リパースタグのうち、別の場所を指すもの（リンク類）に立つビット
pub const NAME_SURROGATE: u32 = 0x2000_0000;

struct Ctx<'a> {
    opt: &'a Options,
    prog: &'a Progress,
    exclude: HashSet<String>,
    /// NTFS のときだけ使う、数え終えたファイル番号
    seen: Option<Vec<Mutex<HashSet<i64>>>>,
    exts: Vec<Mutex<ExtMap>>,
    issues: Mutex<Vec<Issue>>,
    dups: AtomicU64,
}

pub struct Output {
    pub root: Raw,
    pub exts: ExtMap,
    pub issues: Vec<Issue>,
    pub dups: u64,
}

pub fn scan(
    root: &str,
    threads: usize,
    ntfs: bool,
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
        dups: AtomicU64::new(0),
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
        dups: ctx.dups.into_inner(),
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
    let mut buf = vec![0u64; BUF / 8];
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
    let mut subdirs: Vec<String> = vec![];
    let mut files: Vec<(String, u64, u64)> = vec![];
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
                subdirs.push(e.name);
            }
            return true;
        }
        seen_files += 1;
        seen_bytes += e.size;
        let dup = ctx.seen.as_ref().is_some_and(|s| {
            !s[(e.id as u64 % SHARDS as u64) as usize]
                .lock()
                .unwrap()
                .insert(e.id)
        });
        if dup {
            ctx.dups.fetch_add(1, Relaxed);
        } else {
            files.push((e.name, e.size, e.alloc));
        }
        dense = ctx.opt.skip_small
            && seen_files >= ctx.opt.dense_count
            && seen_bytes / seen_files < ctx.opt.dense_avg;
        !dense
    });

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
    let dirs: Vec<Raw> = subdirs
        .par_iter()
        .map(|n| {
            let p = format!("{base}{n}");
            if ctx.exclude.contains(&n.to_lowercase()) {
                issue(p, IssueKind::SkippedName, String::new());
                return Raw {
                    name: n.as_str().into(),
                    flags: DIR | SKIPPED,
                    ..Default::default()
                };
            }
            if ctx.prog.cancelled() {
                return Raw::dir(n);
            }
            visit(ctx, &p, n, false).expect("root 以外は Err を返さない")
        })
        .collect();
    node.children.extend(dirs);
    node.finish();
    Ok(node)
}
