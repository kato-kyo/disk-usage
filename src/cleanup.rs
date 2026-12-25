//! 整理の候補を、スキャン済みの結果から名前で推定する。ディスクは読まない
use crate::model::Scan;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Temp,
    Cache,
    Rebuild,
    Log,
    System,
}

impl Kind {
    pub const ALL: [Kind; 5] = [
        Kind::Temp,
        Kind::Cache,
        Kind::Rebuild,
        Kind::Log,
        Kind::System,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Temp => "一時ファイル",
            Kind::Cache => "キャッシュ",
            Kind::Rebuild => "作り直せるもの",
            Kind::Log => "ログ・ダンプ",
            Kind::System => "Windows の設定",
        }
    }

    pub fn advice(self) -> &'static str {
        match self {
            Kind::Temp => {
                "使っているアプリを閉じてから、中身を確認して消します。作業中のデータが入っていることもあります"
            }
            Kind::Cache => {
                "多くは自動で作り直されますが、次回の起動が遅くなったり、再ダウンロードが必要になったりします"
            }
            Kind::Rebuild => {
                "ビルドやインストールをやり直せば戻ります。開発中のものは残してください"
            }
            Kind::Log => "不具合の調査に使わなければ不要です",
            Kind::System => {
                "直接は消さず、Windows の設定（仮想メモリ、休止状態、ストレージ）から減らします"
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candidate {
    pub id: u32,
    pub kind: Kind,
}

/// これより小さいものは候補に出さない
const MIN: u64 = 1 << 20;

const TEMP: &[&str] = &["temp", "tmp", "$recycle.bin"];
const CACHE: &[&str] = &[
    "cache",
    "caches",
    ".cache",
    "cachestorage",
    "code cache",
    "gpucache",
    "shadercache",
    "d3dscache",
    "dxcache",
    "glcache",
    "htmlcache",
    "inetcache",
    "npm-cache",
    ".npm",
    ".pnpm-store",
    "deriveddatacache",
];
const REBUILD: &[&str] = &[
    "node_modules",
    "__pycache__",
    ".gradle",
    ".next",
    ".turbo",
    ".pytest_cache",
];
const LOG: &[&str] = &[
    "logs",
    "crashdumps",
    "crashes",
    "minidump",
    "livekernelreports",
];
const SYSTEM: &[&str] = &["windows.old", "$windows.~bt", "$windows.~ws"];
/// この中の一般的な名前のフォルダは、動作に必要なことがあるため候補にしない
const PROTECTED: &[&str] = &[
    "windows",
    "program files",
    "program files (x86)",
    "windowsapps",
];

/// インストール済みのアプリや道具が入る場所。中の node_modules などは消すと動かなくなる
fn holds_apps(name: &str) -> bool {
    matches!(name, "appdata" | "programdata" | "nvm" | "resources")
        || (name.starts_with('.') && name.len() > 1)
}

/// 空く見込みの大きい順。候補の中にある候補は、二重に数えないよう出さない
pub fn find(s: &Scan) -> Vec<Candidate> {
    let base = s.root.to_lowercase();
    let mut names = base.trim_end_matches('\\').rsplit('\\');
    let root_name = names.next().unwrap_or("").to_string();
    let root_protected =
        PROTECTED.contains(&root_name.as_str()) || names.any(|n| PROTECTED.contains(&n));

    let root_apps = base.split('\\').any(holds_apps);

    // 親は必ず子より前に並んでいるので、先頭から 1 回たどれば済む
    let mut covered = vec![false; s.nodes.len()];
    let mut protected = vec![false; s.nodes.len()];
    protected[0] = root_protected;
    let mut apps = vec![false; s.nodes.len()];
    apps[0] = root_apps;
    let mut out = vec![];
    for id in 1..s.nodes.len() {
        let n = &s.nodes[id];
        let parent = n.parent as usize;
        covered[id] = covered[parent];
        protected[id] = protected[parent];
        apps[id] = apps[parent];
        if covered[id] || (n.alloc < MIN && !n.is_dir()) {
            continue;
        }
        let name = n.name.to_lowercase();
        if n.is_dir() && PROTECTED.contains(&name.as_str()) {
            protected[id] = true;
            continue;
        }
        if n.alloc < MIN {
            covered[id] = true;
            continue;
        }
        let up = if parent == 0 {
            root_name.clone()
        } else {
            s.nodes[parent].name.to_lowercase()
        };
        let kind = if n.is_dir() {
            dir_kind(s, id, &name, &up, protected[id])
        } else {
            file_kind(&name, &up, protected[id])
        };
        // .gradle などは、その名前自体が候補になるので、親の側だけを見る
        let kind = kind.filter(|k| *k != Kind::Rebuild || !apps[id]);
        apps[id] |= n.is_dir() && holds_apps(&name);
        if let Some(kind) = kind {
            covered[id] = true;
            out.push(Candidate {
                id: id as u32,
                kind,
            });
        }
    }
    out.sort_by_key(|c| std::cmp::Reverse(gain(s, c.id)));
    out
}

/// 消したときに空く見込み。分からなければ占有量
pub fn gain(s: &Scan, id: u32) -> u64 {
    s.freeable(id).unwrap_or(s.nodes[id as usize].alloc)
}

/// 見込みの読み方についての注意
pub fn caution(s: &Scan) -> &'static str {
    if s.links.is_none() {
        "前の版で保存した結果のため、空く見込みは出せません。スキャンし直すと表示されます"
    } else if s.sees_all_links() {
        "空く見込みは、ほかの場所と共有している分（ハードリンク）を除いた量です"
    } else {
        "調べていない場所と共有している分があると、空く量は見込みより少なくなります"
    }
}

fn dir_kind(s: &Scan, id: usize, name: &str, up: &str, protected: bool) -> Option<Kind> {
    let is = |list: &[&str]| list.contains(&name);
    if protected {
        return match (up, name) {
            ("windows", "temp") | ("softwaredistribution", "download") => Some(Kind::Temp),
            ("windows", "logs" | "minidump" | "livekernelreports") => Some(Kind::Log),
            _ => None,
        };
    }
    // ありふれた名前は、中のフォルダも見て判断する
    let has = |list: &[&str]| {
        s.nodes[id].children().any(|c| {
            let c = &s.nodes[c as usize];
            c.is_dir() && list.iter().any(|x| c.name.eq_ignore_ascii_case(x))
        })
    };
    if is(TEMP) {
        Some(Kind::Temp)
    } else if is(CACHE) {
        Some(Kind::Cache)
    } else if is(REBUILD)
        || (name == "target" && has(&["debug", "release"]))
        || (name == "library" && has(&["packagecache", "artifacts", "shadercache"]))
        || (name == "intermediate" && has(&["build"]))
    {
        Some(Kind::Rebuild)
    } else if is(LOG) {
        Some(Kind::Log)
    } else if is(SYSTEM) {
        Some(Kind::System)
    } else {
        None
    }
}

fn file_kind(name: &str, up: &str, protected: bool) -> Option<Kind> {
    if matches!(name, "pagefile.sys" | "hiberfil.sys" | "swapfile.sys") {
        return Some(Kind::System);
    }
    if protected {
        return (up == "windows" && name == "memory.dmp").then_some(Kind::Log);
    }
    match name.rsplit_once('.')?.1 {
        "tmp" => Some(Kind::Temp),
        "log" | "dmp" | "etl" => Some(Kind::Log),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Raw, flatten};

    const MB: u64 = 1 << 20;

    fn dir(name: &str, children: Vec<Raw>) -> Raw {
        let mut d = Raw::dir(name);
        d.children = children;
        d.finish();
        d
    }
    fn file(name: &str, mb: u64) -> Raw {
        Raw {
            name: name.into(),
            size: mb * MB,
            alloc: mb * MB,
            files: 1,
            ..Default::default()
        }
    }
    fn found(root: &str, top: Vec<Raw>) -> Vec<(String, Kind)> {
        let s = Scan {
            root: root.into(),
            method: String::new(),
            unix_time: 0,
            elapsed_ms: 0,
            keep_min: 0,
            volume_used: None,
            hardlink_dups: 0,
            links: None,
            shallow: false,
            note: None,
            exts: vec![],
            issues: vec![],
            nodes: flatten(dir(root, top)),
        };
        find(&s)
            .into_iter()
            .map(|c| (s.path(c.id), c.kind))
            .collect()
    }

    #[test]
    fn picks_candidates() {
        let r = found(
            "C:\\",
            vec![
                file("pagefile.sys", 90),
                dir("Temp", vec![dir("cache", vec![file("a", 80)])]),
                dir(
                    "app",
                    vec![
                        dir("target", vec![dir("release", vec![file("x", 70)])]),
                        dir("Library", vec![dir("PackageCache", vec![file("x", 60)])]),
                        file("run.LOG", 50),
                        dir("tmp", vec![file("small", 0)]),
                    ],
                ),
                // 名前が同じでも、中身が違えば出さない
                dir(
                    "books",
                    vec![
                        dir("target", vec![file("x", 40)]),
                        dir("Library", vec![file("y", 40)]),
                    ],
                ),
            ],
        );
        assert_eq!(
            r,
            [
                ("C:\\pagefile.sys".into(), Kind::System),
                ("C:\\Temp".into(), Kind::Temp),
                ("C:\\app\\target".into(), Kind::Rebuild),
                ("C:\\app\\Library".into(), Kind::Rebuild),
                ("C:\\app\\run.LOG".into(), Kind::Log),
            ]
        );
    }

    #[test]
    fn keeps_installed_apps() {
        let nm = |n: &str| dir(n, vec![dir("node_modules", vec![file("a", 9)])]);
        assert!(
            found(
                "C:\\Users\\x",
                vec![nm("nvm"), nm("AppData"), nm(".tool"), nm("resources")]
            )
            .is_empty()
        );
        assert!(found("C:\\Users\\x\\AppData\\Local", vec![nm("app")]).is_empty());
        let r = found(
            "C:\\Users\\x",
            vec![nm("project"), dir(".gradle", vec![file("a", 5)])],
        );
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn protects_system_folders() {
        let win = || {
            vec![
                dir("Temp", vec![file("a", 9)]),
                dir("servicing", vec![dir("cache", vec![file("b", 8)])]),
            ]
        };
        let want = [("C:\\Windows\\Temp".to_string(), Kind::Temp)];
        assert_eq!(found("C:\\", vec![dir("Windows", win())]), want);
        assert_eq!(found("C:\\Windows", win()), want);
        assert!(
            found(
                "C:\\Program Files\\App",
                vec![dir("cache", vec![file("a", 9)])]
            )
            .is_empty()
        );
    }
}
