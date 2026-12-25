use clap::{Args, Parser, Subcommand, ValueEnum};
use disk_usage::cache;
use disk_usage::cleanup;
use disk_usage::model::*;
use disk_usage::scan::{self, Mode, Options, Progress};
use disk_usage::win;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc;
use std::time::Duration;

/// Windows のディスク使用量を調べる（読み取り専用。ファイルの変更や削除はしない）
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// ドライブの一覧と空き容量を表示する
    Drives {
        #[arg(long)]
        json: bool,
    },
    /// フォルダまたはドライブを調べる
    Scan {
        /// 例: D: や C:\Users
        path: String,
        #[command(flatten)]
        scan: ScanArgs,
        #[command(flatten)]
        view: View,
        /// 結果をファイルに保存する（show や GUI で開ける）
        #[arg(long, value_name = "FILE")]
        save: Option<PathBuf>,
    },
    /// 自動で保存した前回の結果をすべて消す
    Forget,
    /// 前回の結果、または保存した結果を表示する
    Show {
        /// 調べた場所（例: D:）か、--save で保存したファイル
        target: String,
        #[command(flatten)]
        view: View,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    /// 管理者で NTFS ドライブ全体なら mft、それ以外は walk
    Auto,
    /// NTFS の管理表を直接読む（管理者権限が必要）
    Mft,
    /// フォルダを順に列挙する
    Walk,
}

#[derive(Args)]
struct ScanArgs {
    #[arg(long, value_enum, default_value = "auto")]
    mode: ModeArg,
    /// サブフォルダを開かず、直下だけを調べる
    #[arg(long)]
    shallow: bool,
    /// 細かいファイルが多い場所をスキップする（walk のみ）
    #[arg(long)]
    skip_small: bool,
    /// --skip-small で打ち切るまでに読むファイル数
    #[arg(long, default_value_t = 2000, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    small_count: u64,
    /// --skip-small で「細かい」とみなす平均サイズ
    #[arg(long, default_value = "64KB", value_name = "SIZE", value_parser = parse_size)]
    small_avg: u64,
    /// 開かないフォルダ名（複数指定可、walk のみ）
    #[arg(long, value_name = "NAME")]
    exclude: Vec<String>,
    /// これ未満のファイルは個別に記録せず合計だけ残す
    #[arg(long, default_value = "1MB", value_name = "SIZE", value_parser = parse_size)]
    keep_min: u64,
    /// 並列数（既定: SSD は最大 8、HDD は 1、不明なら 2）
    #[arg(long)]
    threads: Option<usize>,
    /// 低優先度 I/O を使わない
    #[arg(long)]
    full_speed: bool,
    /// 今回の結果を、次回の表示用に保存しない
    #[arg(long)]
    no_store: bool,
}

#[derive(Args)]
struct View {
    /// 大きいファイルと、各フォルダの子の表示件数
    #[arg(long, default_value_t = 20)]
    top: usize,
    /// フォルダツリーを表示する深さ
    #[arg(long, default_value_t = 2)]
    depth: usize,
    /// これ未満の項目を表示しない
    #[arg(long, default_value = "0", value_name = "SIZE", value_parser = parse_size)]
    min_size: u64,
    /// JSON で出力する
    #[arg(long)]
    json: bool,
    /// スキップした場所や読めなかった場所をすべて表示する
    #[arg(long)]
    issues: bool,
    /// 一時ファイルやキャッシュなど、整理の候補を表示する
    #[arg(long)]
    cleanup: bool,
}

fn main() {
    let r = match Cli::parse().cmd {
        Cmd::Drives { json } => drives(json),
        Cmd::Scan {
            path,
            scan,
            view,
            save,
        } => run_scan(&path, scan, &view, save),
        Cmd::Forget => cache::dir()
            .map_or(Ok(0), |d| cache::clear(&d))
            .map(|n| println!("{n} 件の保存データを消しました"))
            .map_err(|e| format!("消せませんでした: {e}")),
        Cmd::Show { target, view } => {
            let file = PathBuf::from(&target);
            let scan = if file.is_file() {
                Scan::load(&file)
            } else {
                cache::dir()
                    .and_then(|d| cache::load(&d, &target))
                    .ok_or(format!("{target} の前回の結果はありません"))
            };
            scan.and_then(|s| show(&s, &view))
        }
    };
    if let Err(e) = r {
        eprintln!("エラー: {e}");
        std::process::exit(1);
    }
}

/// head などで出力先が閉じられても異常終了しないようにまとめて書く
fn emit(s: &str) -> Result<(), String> {
    match std::io::stdout().write_all(s.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.to_string()),
        _ => Ok(()),
    }
}

fn drives(json: bool) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    let letters = win::drive_letters();
    for &l in &letters {
        let tx = tx.clone();
        std::thread::spawn(move || tx.send((l, win::drive(l))));
    }
    drop(tx);
    // 応答しないドライブがあっても、ほかの結果は表示する
    let mut got = vec![];
    let end = std::time::Instant::now() + Duration::from_secs(30);
    while let Ok(x) = rx.recv_timeout(end.saturating_duration_since(std::time::Instant::now())) {
        got.push(x);
    }
    got.sort_by_key(|x| x.0);
    for l in letters.iter().filter(|l| !got.iter().any(|g| g.0 == **l)) {
        eprintln!("{l}: 30 秒以内に応答がありません");
    }
    let list: Vec<_> = got.into_iter().filter_map(|x| x.1).collect();
    if json {
        return emit(&(serde_json::to_string_pretty(&list).map_err(|e| e.to_string())? + "\n"));
    }
    let mut out = String::new();
    for d in list {
        let used = d.total - d.free;
        out += &format!(
            "{}:  空き {:>10} / {:>10}  使用 {:>5.1}%  {:<6} {:<11} {:<26} {}\n",
            d.letter,
            human(d.free),
            human(d.total),
            pct(used, d.total),
            d.fs,
            d.kind_long(),
            d.model,
            d.label
        );
    }
    emit(&out)
}

fn run_scan(path: &str, a: ScanArgs, view: &View, save: Option<PathBuf>) -> Result<(), String> {
    let opt = Options {
        mode: match a.mode {
            ModeArg::Auto => Mode::Auto,
            ModeArg::Mft => Mode::Mft,
            ModeArg::Walk => Mode::Walk,
        },
        keep_min: a.keep_min,
        shallow: a.shallow,
        skip_small: a.skip_small,
        dense_count: a.small_count,
        dense_avg: a.small_avg,
        exclude: a.exclude,
        threads: a.threads,
        full_speed: a.full_speed,
        ..Default::default()
    };
    let no_store = a.no_store;
    let prog = Progress::default();
    let tty = std::io::stderr().is_terminal();
    let (tx, rx) = mpsc::channel();
    let mut current = String::new();
    let result = std::thread::scope(|s| {
        s.spawn(|| {
            let r = scan::run(path, &opt, &prog);
            let _ = tx.send(r);
        });
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(r) => break r,
                Err(mpsc::RecvTimeoutError::Timeout) if tty => {
                    prog.read_current(&mut current);
                    let cur: String = current.chars().take(50).collect();
                    let n = commas(prog.files.load(Relaxed));
                    eprint!("\r\x1b[K{n} 件  {}  {cur}", human(prog.bytes.load(Relaxed)));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break Err("スキャンが異常終了しました".into()),
            }
        }
    });
    if tty {
        eprint!("\r\x1b[K");
    }
    let scan = result?;
    if scan.method == "mft" && (opt.skip_small || !opt.exclude.is_empty()) {
        eprintln!(
            "注: mft 方式は全体を一度に読むため、スキップ指定は使っていません（--mode walk で有効）"
        );
    }
    if !no_store
        && !scan.shallow
        && let Some(Err(e)) = cache::dir().map(|d| cache::store(&d, &scan))
    {
        eprintln!("注: 次回表示用の結果を保存できません: {e}");
    }
    // 保存に失敗しても、時間をかけて得た結果は表示する
    let saved = save.map_or(Ok(()), |f| {
        scan.save(&f)?;
        eprintln!("保存しました: {}", f.display());
        Ok(())
    });
    show(&scan, view)?;
    saved
}

fn pct(a: u64, b: u64) -> f64 {
    if b == 0 {
        0.0
    } else {
        a as f64 * 100.0 / b as f64
    }
}

fn count_issues(s: &Scan) -> Vec<(IssueKind, usize)> {
    [
        IssueKind::Unreadable,
        IssueKind::SkippedName,
        IssueKind::SkippedDense,
    ]
    .into_iter()
    .map(|k| (k, s.issues.iter().filter(|i| i.kind == k).count()))
    .filter(|x| x.1 > 0)
    .collect()
}

fn show(s: &Scan, v: &View) -> Result<(), String> {
    if v.json {
        return show_json(s, v);
    }
    let r = &s.nodes[0];
    let mut o = format!(
        "{}\n占有量 {}  見かけのサイズ {}  {} ファイル  （{} 方式 {:.1} 秒）\n",
        s.root,
        human(r.alloc),
        human(r.size),
        commas(r.files),
        s.method,
        s.elapsed_ms as f64 / 1000.0
    );
    if s.hardlink_dups > 0 {
        o += &format!(
            "ハードリンクの重複 {} 件は 1 回だけ数えました\n",
            commas(s.hardlink_dups)
        );
    }
    if let Some(u) = s.volume_used {
        o += &format!(
            "ドライブの使用量 {}（集計との差 {}）\n",
            human(u),
            human(u.abs_diff(r.alloc))
        );
    }
    o += &format!("{}\n", cache::taken_at(s));
    if s.shallow {
        o += "※ 直下のみの結果です。サブフォルダの中は数えていません\n";
    }
    if let Some(n) = &s.note {
        o += &format!("※ {n}\n");
    }
    if s.is_partial() {
        o += "※ スキップした場所があるため、合計は実際より少なくなっています\n";
    }
    o += "\n■ フォルダ\n";
    tree(s, 0, 1, v, &mut o);
    o += "\n■ 大きいファイル\n";
    for id in s.top_files(v.top) {
        let n = &s.nodes[id as usize];
        if n.alloc >= v.min_size {
            o += &format!("{:>10}  {}\n", human(n.alloc), s.path(id));
        }
    }
    o += "\n■ 拡張子\n";
    for e in s
        .exts
        .iter()
        .take(v.top.min(15))
        .filter(|e| e.alloc >= v.min_size)
    {
        let name = if e.ext.is_empty() {
            "(なし)".into()
        } else {
            format!(".{}", e.ext)
        };
        o += &format!(
            "{:>10}  {:>10} 件  {name}\n",
            human(e.alloc),
            commas(e.files)
        );
    }
    if v.cleanup {
        o += "\n■ 整理候補（名前からの推定。消す前に中身を確認してください）\n";
        o += &format!("{}\n", cleanup::caution(s));
        let all = cleanup::find(s);
        for k in cleanup::Kind::ALL {
            let ids: Vec<u32> = all.iter().filter(|c| c.kind == k).map(|c| c.id).collect();
            if ids.is_empty() {
                continue;
            }
            let sum = ids.iter().map(|&i| cleanup::gain(s, i)).sum();
            o += &format!(
                "[{}] {}  {} か所: {}\n",
                k.label(),
                human(sum),
                ids.len(),
                k.advice()
            );
            for &i in ids.iter().take(v.top) {
                if s.nodes[i as usize].alloc >= v.min_size {
                    let n = &s.nodes[i as usize];
                    o += &format!("{:>10}  {}", human(cleanup::gain(s, i)), s.path(i));
                    if n.shared > 0 {
                        o += &format!(
                            "  （占有量 {} のうち {} は共有）",
                            human(n.alloc),
                            human(n.shared)
                        );
                    }
                    o.push('\n');
                    for (to, n) in s
                        .shared_with(i)
                        .into_iter()
                        .take(3)
                        .filter(|x| x.1 >= 1 << 20)
                    {
                        o += &format!("{:>14}共有先 {:>10}  {}\n", "", human(n), s.path(to));
                    }
                }
            }
        }
    }
    let counts = count_issues(s);
    if !counts.is_empty() {
        o += "\n■ 数えていない場所\n";
        for (k, n) in counts {
            o += &format!("{}: {} か所\n", k.label(), commas(n as u64));
        }
        if v.issues {
            for i in &s.issues {
                o += &format!("  [{}] {} {}\n", i.kind.label(), i.path, i.detail);
            }
        } else {
            o += "（--issues で一覧を表示）\n";
        }
    }
    emit(&o)
}

fn tree(s: &Scan, id: u32, depth: usize, v: &View, o: &mut String) {
    if depth > v.depth {
        return;
    }
    let p = &s.nodes[id as usize];
    let dirs: Vec<u32> = p
        .children()
        .filter(|&c| s.nodes[c as usize].is_dir())
        .collect();
    for &c in dirs.iter().take(v.top) {
        let n = &s.nodes[c as usize];
        if n.alloc < v.min_size && n.flags & UNSCANNED == 0 {
            break;
        }
        let mark = match n.flags {
            f if f & LINK != 0 => "  [リンク]",
            f if f & UNSCANNED != 0 => "  [未調査]",
            f if f & SKIPPED != 0 => "  [スキップ]",
            f if f & ERROR != 0 => "  [読み取り不可]",
            _ => "",
        };
        let (size, share) = if n.flags & UNSCANNED != 0 {
            ("-".into(), String::new())
        } else {
            (
                human(n.alloc),
                format!("{:.1}%", pct(n.alloc, s.nodes[0].alloc)),
            )
        };
        *o += &format!(
            "{size:>10} {share:>6}  {}{}{mark}\n",
            "    ".repeat(depth - 1),
            n.name
        );
        tree(s, c, depth + 1, v, o);
    }
    if dirs.len() > v.top {
        *o += &format!(
            "{:>19}{}…ほか {} フォルダ\n",
            "",
            "    ".repeat(depth - 1),
            dirs.len() - v.top
        );
    }
}

fn show_json(s: &Scan, v: &View) -> Result<(), String> {
    use serde_json::{Value, json};
    fn dirs(s: &Scan, id: u32, depth: usize, v: &View) -> Vec<Value> {
        if depth > v.depth {
            return vec![];
        }
        s.nodes[id as usize]
            .children()
            .filter(|&c| s.nodes[c as usize].is_dir() && s.nodes[c as usize].alloc >= v.min_size)
            .take(v.top)
            .map(|c| {
                let n = &s.nodes[c as usize];
                json!({
                    "path": s.path(c), "alloc": n.alloc, "size": n.size, "files": n.files,
                    "unscanned": n.flags & UNSCANNED != 0, "skipped": n.flags & SKIPPED != 0, "error": n.flags & ERROR != 0,
                    "link": n.flags & LINK != 0, "dirs": dirs(s, c, depth + 1, v),
                })
            })
            .collect()
    }
    let r = &s.nodes[0];
    let files: Vec<_> = s
        .top_files(v.top)
        .into_iter()
        .map(|i| (i, &s.nodes[i as usize]))
        .filter(|(_, n)| n.alloc >= v.min_size)
        .map(|(i, n)| json!({ "path": s.path(i), "alloc": n.alloc, "size": n.size }))
        .collect();
    let mut j = json!({
        "root": s.root, "method": s.method, "elapsed_ms": s.elapsed_ms, "unix_time": s.unix_time,
        "alloc": r.alloc, "size": r.size, "files": r.files, "volume_used": s.volume_used,
        "shallow": s.shallow, "partial": s.is_partial(), "hardlink_dups": s.hardlink_dups,
        "dirs": dirs(s, 0, 1, v), "top_files": files, "exts": s.exts.iter().take(v.top).collect::<Vec<_>>(),
        "issue_count": s.issues.len(), "note": s.note,
    });
    if v.cleanup {
        j["cleanup"] = cleanup::find(s)
            .into_iter()
            .map(|c| json!({ "path": s.path(c.id), "alloc": s.nodes[c.id as usize].alloc, "freeable": s.freeable(c.id), "kind": c.kind.label() }))
            .collect();
    }
    if v.issues {
        j["issues"] = json!(s.issues);
    }
    emit(&(serde_json::to_string_pretty(&j).map_err(|e| e.to_string())? + "\n"))
}
