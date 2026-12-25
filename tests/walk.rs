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

#[test]
fn cache_round_trip() {
    use disk_usage::cache;
    let d = fixture("cache");
    let (src, store) = (d.join("src"), d.join("store"));
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("sub/a.bin"), vec![1; 5000]).unwrap();
    let path = src.to_str().unwrap();
    assert!(cache::load(&store, path).is_none());

    let s = scan(&src, &opts());
    cache::store(&store, &s).unwrap();
    // 大文字と小文字、末尾の区切りの違いは同じ場所とみなす
    assert_eq!(
        cache::load(&store, &format!("{}\\", path.to_uppercase())).unwrap(),
        s
    );
    assert!(cache::load(&store, &format!("{path}\\sub")).is_none());

    std::thread::sleep(std::time::Duration::from_millis(50));
    let sub = scan(&src.join("sub"), &opts());
    cache::store(&store, &sub).unwrap();
    assert_eq!(cache::latest(&store).unwrap(), sub);
    cache::store(&store, &s).unwrap();
    assert_eq!(
        fs::read_dir(&store).unwrap().count(),
        2,
        "同じ場所は上書きする"
    );

    // 名前が平文で残らず、壊れたファイルは無視する
    for e in fs::read_dir(&store).unwrap() {
        let p = e.unwrap().path();
        let b = fs::read(&p).unwrap();
        assert!(!b.windows(5).any(|w| w == b"a.bin" || w == b"nodes"));
        fs::write(&p, &b[..b.len() - 1]).unwrap();
    }
    assert!(cache::latest(&store).is_none());

    // 「保存しない」では書かず、消去しても設定は残る
    cache::set_enabled(&store, false).unwrap();
    fs::write(store.join("old.json"), b"{}").unwrap();
    assert_eq!(cache::clear(&store).unwrap(), 3);
    cache::store(&store, &s).unwrap();
    assert!(!cache::enabled(&store) && cache::load(&store, path).is_none());
    cache::set_enabled(&store, true).unwrap();
    cache::store(&store, &s).unwrap();
    assert!(cache::load(&store, path).is_some());
}

#[test]
fn loads_old_format() {
    let d = fixture("old");
    let f = d.join("old.json");
    let j = r#"{"root":"D:\\\\","method":"walk","unix_time":0,"elapsed_ms":0,"keep_min":1,"volume_used":null,
        "hardlink_dups":0,"exts":[],"issues":[],"nodes":[{"name":"D:","parent":0,"first":0,"count":0,
        "size":7,"alloc":8,"files":1,"flags":1,"small":{"files":1,"size":7,"alloc":8}}]}"#;
    fs::write(&f, j).unwrap();
    let s = Scan::load(&f).unwrap();
    assert_eq!((s.nodes[0].size, s.nodes[0].small.alloc), (7, 8));
}

#[test]
fn shared_by_hard_links() {
    let d = fixture("links");
    for p in ["cache/x", "envs/a/lib", "envs/b/lib"] {
        fs::create_dir_all(d.join(p)).unwrap();
    }
    let big = |p: &str, kb: usize| fs::write(d.join(p), vec![1; kb << 10]).unwrap();
    let link = |a: &str, b: &str| fs::hard_link(d.join(a), d.join(b)).unwrap();
    big("cache/x/only", 100);
    big("cache/x/both", 200);
    link("cache/x/both", "envs/a/lib/both");
    link("cache/x/both", "envs/b/lib/both");
    // 同じフォルダの中だけで共有しているものは、まとめて消せば空く
    big("cache/x/inside", 400);
    link("cache/x/inside", "cache/inside");

    // 1 スレッドなら名前順に調べるので、容量は cache 側に計上される
    let o = Options {
        threads: Some(1),
        id_order: Some(false),
        ..opts()
    };
    let s = scan(&d, &o);
    let id = |n: &str| s.nodes.iter().position(|x| &*x.name == n).unwrap() as u32;
    let kb = |n: &str| s.freeable(id(n)).unwrap() >> 10;
    assert_eq!(kb("cache"), 500);
    assert_eq!(s.nodes[id("cache") as usize].shared >> 10, 200);
    assert_eq!(
        s.nodes[id("x") as usize].alloc - s.nodes[id("x") as usize].shared,
        s.freeable(id("x")).unwrap()
    );
    assert_eq!(s.nodes[0].shared, 0, "全体を消せばすべて空く");
    let to: Vec<_> = s
        .shared_with(id("cache"))
        .into_iter()
        .map(|(i, n)| (s.path(i), n >> 10))
        .collect();
    assert_eq!(to.len(), 2);
    assert!(
        to.iter()
            .all(|(p, n)| *n == 200 && (p.ends_with("envs\\a") || p.ends_with("envs\\b"))),
        "{to:?}"
    );
    assert!(
        s.freeable_text(id("cache")).starts_with("最大"),
        "フォルダだけの調査では確定しない"
    );

    // 計上していない側から見ても、共有先が分かる
    let a = s.shared_with(id("a"));
    assert!(
        a.iter()
            .any(|(i, n)| s.path(*i).contains("cache") && n >> 10 == 200),
        "{a:?}"
    );

    // どの順で調べても、消して空く量の合計は変わらない
    for _ in 0..5 {
        let s = scan(&d, &opts());
        assert_eq!(s.nodes[0].shared, 0);
        let c = s.nodes.iter().position(|x| &*x.name == "cache").unwrap() as u32;
        assert_eq!(s.freeable(c).unwrap() >> 10, 500);
    }
}
