use disk_usage::model::*;
use disk_usage::scan::{Mode, Options, Progress, run};
use std::fs;
use std::path::PathBuf;

/// テスト用フォルダを作る。後始末は CARGO_TARGET_TMPDIR に任せ、ここでは削除しない
fn fixture(name: &str) -> PathBuf {
    let id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR").replace('/', "\\")).join(format!("{name}-{id}"));
    fs::create_dir_all(&d).unwrap();
    d
}

fn opts() -> Options {
    Options {
        mode: Mode::Walk,
        keep_min: 1000,
        threads: Some(4),
        full_speed: true,
        ..Default::default()
    }
}

fn scan(d: &std::path::Path, o: &Options) -> Scan {
    run(d.to_str().unwrap(), o, &Progress::default()).unwrap()
}

#[test]
fn counts_links_and_round_trip() {
    let d = fixture("basic");
    fs::create_dir_all(d.join("日本語/深い")).unwrap();
    fs::write(d.join("日本語/深い/big.BIN"), vec![1; 50_000]).unwrap();
    fs::write(d.join("small.txt"), b"abc").unwrap();
    fs::hard_link(d.join("日本語/深い/big.BIN"), d.join("same.bin")).unwrap();
    // ジャンクションをたどると無限ループになる
    let ok = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(d.join("loop"))
        .arg(&d)
        .output()
        .unwrap();
    assert!(ok.status.success());

    let s = scan(&d, &opts());
    let r = &s.nodes[0];
    assert_eq!((r.files, r.size, s.hardlink_dups), (2, 50_003, 1));
    assert!(r.alloc >= 50_000);
    assert_eq!(r.small.files, 1);
    assert!(
        s.nodes
            .iter()
            .any(|n| &*n.name == "loop" && n.flags & LINK != 0 && n.count == 0)
    );
    assert_eq!(s.exts[0].ext, "bin");
    assert!(!s.is_partial());

    let f = d.join("saved.json");
    s.save(&f).unwrap();
    assert_eq!(Scan::load(&f).unwrap(), s);
    fs::write(&f, r#"{"root":"x"}"#).unwrap();
    assert!(Scan::load(&f).is_err());
}

#[test]
fn many_entries_cross_buffer() {
    let d = fixture("many");
    for i in 0..1500 {
        fs::write(d.join(format!("file-with-a-long-name-{i:05}.dat")), b"x").unwrap();
    }
    let s = scan(&d, &opts());
    assert_eq!((s.nodes[0].files, s.nodes[0].size), (1500, 1500));
}

#[test]
fn skip_small() {
    let d = fixture("skip");
    for sub in ["Node_Modules", "dense", "normal", "mine"] {
        fs::create_dir(d.join(sub)).unwrap();
        for i in 0..30 {
            fs::write(d.join(sub).join(format!("{i}")), b"x").unwrap();
        }
    }
    fs::write(d.join("normal/0"), vec![0; 3 << 20]).unwrap();

    let all = scan(&d, &opts());
    assert_eq!(all.nodes[0].files, 120);

    let o = Options {
        skip_small: true,
        dense_count: 10,
        exclude: vec!["MINE".into()],
        ..opts()
    };
    let s = scan(&d, &o);
    let kind = |k| s.issues.iter().filter(|i| i.kind == k).count();
    assert_eq!(kind(IssueKind::SkippedName), 2);
    assert_eq!(kind(IssueKind::SkippedDense), 1);
    assert_eq!(
        s.nodes[0].files,
        10 + 30,
        "dense は 10 件で中断し、大きいファイルを含む normal は最後まで読む"
    );
    assert!(s.is_partial());
}

#[test]
fn errors() {
    let p = Progress::default();
    assert!(run(r"C:\no-such-folder-xyz", &opts(), &p).is_err());
    let e = run(r"\\server\share", &opts(), &p).unwrap_err();
    assert!(e.contains("対象外"), "{e}");
    assert!(
        run(
            r"C:\Windows",
            &Options {
                mode: Mode::Mft,
                ..opts()
            },
            &p
        )
        .is_err()
    );
    p.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(run(r"C:\Windows", &opts(), &p).is_err());
}

#[test]
fn skip_many_small_dirs() {
    let d = fixture("many-dirs");
    for (top, big) in [("cache", false), ("photos", true)] {
        for i in 0..40 {
            let p = d.join(top).join(format!("{i:03}"));
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("a"), b"x").unwrap();
            if big {
                fs::write(p.join("b"), vec![0; 5000]).unwrap();
            }
        }
    }
    let o = Options {
        skip_small: true,
        dense_dirs: 32,
        ..opts()
    };
    let s = scan(&d, &o);
    // cache は 16 個だけ調べて打ち切り、大きいファイルがある photos はすべて読む
    assert_eq!(s.nodes[0].files, 16 + 80);
    assert_eq!(s.issues.len(), 1);
    assert!(s.issues[0].path.ends_with("cache"));
    assert_eq!(scan(&d, &opts()).nodes[0].files, 120);
}

#[test]
fn shallow() {
    let d = fixture("shallow");
    fs::create_dir(d.join("sub")).unwrap();
    fs::write(d.join("sub/inner"), b"xx").unwrap();
    fs::write(d.join("a"), b"x").unwrap();
    let o = Options {
        shallow: true,
        ..opts()
    };
    let s = scan(&d, &o);
    assert_eq!((s.nodes[0].files, s.nodes[0].size), (1, 1));
    assert!(s.shallow && s.nodes.len() == 2 && s.nodes[1].flags & UNSCANNED != 0);
}
