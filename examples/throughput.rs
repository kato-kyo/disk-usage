//! 条件ごとの読み取り速度を、キャッシュに載っていないフォルダで比べる。
//! 同じ場所を 2 度読むとキャッシュで速くなるため、指定した深さのフォルダを各条件へ順に割り当てる。
//! 割り当てたフォルダの中身に差があると、結果は大きくばらつく。小さな差は判断材料にしないこと。
//! 使い方: cargo run --release --example throughput -- <フォルダ> <1 条件あたりの秒数> <深さ>
use disk_usage::scan::{Mode, Options, Progress, run};
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let limit = Duration::from_secs(a[2].parse().unwrap());
    let mut dirs = vec![std::path::PathBuf::from(&a[1])];
    for _ in 0..a[3].parse().unwrap() {
        dirs = dirs
            .iter()
            .filter_map(|d| std::fs::read_dir(d).ok())
            .flat_map(|r| r.flatten())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .collect();
    }
    println!("{} 個のフォルダを配分", dirs.len());
    // 隣り合うフォルダは似ているので、名前順のまま配る
    dirs.sort();
    // (並列数, MFT の並び順, 通常の優先度)
    let conf = [
        (1, false, false),
        (1, true, false),
        (4, true, false),
        (1, true, true),
    ];
    let mut sum = [(0u64, 0u64, Duration::ZERO); 4];
    for (i, d) in dirs.iter().enumerate() {
        let c = i % conf.len();
        let left = limit.saturating_sub(sum[c].2);
        if left.is_zero() {
            continue;
        }
        let opt = Options {
            mode: Mode::Walk,
            threads: Some(conf[c].0),
            id_order: Some(conf[c].1),
            full_speed: conf[c].2,
            ..Default::default()
        };
        let p = Progress::default();
        let t = Instant::now();
        std::thread::scope(|s| {
            let h = s.spawn(|| run(d.to_str().unwrap(), &opt, &p).map(|_| ()));
            while !h.is_finished() {
                if t.elapsed() > left {
                    p.cancel.store(true, Relaxed);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let s = &mut sum[c];
        *s = (
            s.0 + p.dirs.load(Relaxed),
            s.1 + p.files.load(Relaxed),
            s.2 + t.elapsed(),
        );
    }
    for ((threads, order, fast), (d, f, t)) in conf.iter().zip(sum) {
        let s = t.as_secs_f64().max(0.001);
        println!(
            "threads={threads} id_order={order} full_speed={fast}: {d} dirs {f} files {s:.1}s  {:.0} dirs/s {:.0} files/s",
            d as f64 / s,
            f as f64 / s
        );
    }
}
