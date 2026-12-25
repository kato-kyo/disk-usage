use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const DIR: u8 = 1;
/// 開けなかった、または途中で読めなくなった
pub const ERROR: u8 = 2;
/// ジャンクションやシンボリックリンク（たどらない）
pub const LINK: u8 = 4;
/// オプションにより読み飛ばした
pub const SKIPPED: u8 = 8;
/// 「直下のみ」のため開いていない
pub const UNSCANNED: u8 = 16;

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// 個別に保持しない小さなファイルの合計
#[derive(Clone, Copy, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct Small {
    pub files: u64,
    pub size: u64,
    pub alloc: u64,
}

/// 走査中に組み立てる入れ子の木
#[derive(Default, Debug)]
pub struct Raw {
    pub name: Box<str>,
    pub size: u64,
    pub alloc: u64,
    pub files: u64,
    pub flags: u8,
    pub small: Small,
    /// 走査中にフォルダを見分ける番号。0 は番号なし
    pub key: u32,
    pub children: Vec<Raw>,
}

impl Raw {
    pub fn dir(name: &str) -> Self {
        Raw {
            name: name.into(),
            flags: DIR,
            ..Default::default()
        }
    }

    pub fn add_file(&mut self, name: &str, size: u64, alloc: u64, keep_min: u64) {
        if size.max(alloc) >= keep_min {
            self.children.push(Raw {
                name: name.into(),
                size,
                alloc,
                files: 1,
                ..Default::default()
            });
        } else {
            self.small.files += 1;
            self.small.size += size;
            self.small.alloc += alloc;
        }
    }

    /// 子の合計を自分に反映する。子がすべて確定してから一度だけ呼ぶ
    pub fn finish(&mut self) {
        self.size += self.small.size;
        self.alloc += self.small.alloc;
        self.files += self.small.files;
        for c in &self.children {
            self.size += c.size;
            self.alloc += c.alloc;
            self.files += c.files;
        }
        self.children
            .sort_by_key(|c| std::cmp::Reverse((c.alloc, c.size)));
        self.children.shrink_to_fit();
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// 外のフォルダとハードリンクで共有していて、消しても空かない量
    #[serde(rename = "h", default, skip_serializing_if = "is_default")]
    pub shared: u64,
    // 件数が多いので、保存時は項目名を短くし、空の値を省く
    #[serde(rename = "n", alias = "name")]
    pub name: Box<str>,
    #[serde(rename = "p", alias = "parent")]
    pub parent: u32,
    #[serde(
        rename = "i",
        alias = "first",
        default,
        skip_serializing_if = "is_default"
    )]
    pub first: u32,
    #[serde(
        rename = "c",
        alias = "count",
        default,
        skip_serializing_if = "is_default"
    )]
    pub count: u32,
    #[serde(
        rename = "s",
        alias = "size",
        default,
        skip_serializing_if = "is_default"
    )]
    pub size: u64,
    #[serde(
        rename = "a",
        alias = "alloc",
        default,
        skip_serializing_if = "is_default"
    )]
    pub alloc: u64,
    #[serde(
        rename = "f",
        alias = "files",
        default,
        skip_serializing_if = "is_default"
    )]
    pub files: u64,
    #[serde(
        rename = "g",
        alias = "flags",
        default,
        skip_serializing_if = "is_default"
    )]
    pub flags: u8,
    #[serde(
        rename = "m",
        alias = "small",
        default,
        skip_serializing_if = "is_default"
    )]
    pub small: Small,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.flags & DIR != 0
    }
    pub fn children(&self) -> std::ops::Range<u32> {
        self.first..self.first + self.count
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtStat {
    pub ext: String,
    pub files: u64,
    pub size: u64,
    pub alloc: u64,
}

pub type ExtMap = HashMap<Box<str>, (u64, u64, u64)>;

pub fn add_ext(map: &mut ExtMap, name: &str, size: u64, alloc: u64) {
    let ext = match name.rsplit_once('.') {
        Some((stem, e)) if !stem.is_empty() && !e.is_empty() && e.len() <= 16 => e,
        _ => "",
    };
    let lower;
    let key = if ext.bytes().any(|b| b.is_ascii_uppercase()) {
        lower = ext.to_ascii_lowercase();
        lower.as_str()
    } else {
        ext
    };
    let v = match map.get_mut(key) {
        Some(v) => v,
        None => map.entry(key.into()).or_default(),
    };
    v.0 += 1;
    v.1 += size;
    v.2 += alloc;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IssueKind {
    /// 権限不足などで読めなかった
    Unreadable,
    /// 名前指定でスキップした
    SkippedName,
    /// 小さなファイルが多いため途中で打ち切った
    SkippedDense,
}

impl IssueKind {
    pub fn label(self) -> &'static str {
        match self {
            IssueKind::Unreadable => "読み取り不可",
            IssueKind::SkippedName => "名前でスキップ",
            IssueKind::SkippedDense => "細かいファイルが多く打ち切り",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Issue {
    pub path: String,
    pub kind: IssueKind,
    pub detail: String,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Scan {
    pub root: String,
    /// "mft" または "walk"
    pub method: String,
    pub unix_time: u64,
    pub elapsed_ms: u64,
    pub keep_min: u64,
    /// ドライブ全体を調べたときの、OS が報告する使用量
    pub volume_used: Option<u64>,
    pub hardlink_dups: u64,
    /// ハードリンクの共有先。調べていない古い結果では None
    #[serde(default)]
    pub links: Option<Vec<crate::links::Link>>,
    /// 直下だけを調べた結果か
    #[serde(default)]
    pub shallow: bool,
    /// 方式の切り替えなど、結果を読むうえでの注意
    #[serde(default)]
    pub note: Option<String>,
    pub exts: Vec<ExtStat>,
    pub issues: Vec<Issue>,
    pub nodes: Vec<Node>,
}

/// 入れ子の木を、兄弟が連続して並ぶ配列に変換する
pub fn flatten(root: Raw) -> Vec<Node> {
    flatten_keys(root).0
}

/// `Raw::key` から配列の位置を引く表も返す
pub fn flatten_keys(mut root: Raw) -> (Vec<Node>, HashMap<u32, u32>) {
    fn node(r: &mut Raw, parent: u32) -> Node {
        Node {
            name: std::mem::take(&mut r.name),
            parent,
            first: 0,
            count: 0,
            size: r.size,
            alloc: r.alloc,
            files: r.files,
            flags: r.flags,
            small: r.small,
            shared: 0,
        }
    }
    let mut keys = HashMap::from([(root.key, 0)]);
    let mut out = vec![node(&mut root, 0)];
    let mut queue = std::collections::VecDeque::from([(0u32, root.children)]);
    while let Some((id, children)) = queue.pop_front() {
        out[id as usize].first = out.len() as u32;
        out[id as usize].count = children.len() as u32;
        for mut c in children {
            let cid = out.len() as u32;
            out.push(node(&mut c, id));
            if c.key != 0 {
                keys.insert(c.key, cid);
            }
            if !c.children.is_empty() {
                queue.push_back((cid, c.children));
            }
        }
    }
    (out, keys)
}

pub fn ext_vec(map: ExtMap) -> Vec<ExtStat> {
    let mut v: Vec<_> = map
        .into_iter()
        .map(|(e, (files, size, alloc))| ExtStat {
            ext: e.into(),
            files,
            size,
            alloc,
        })
        .collect();
    v.sort_unstable_by(|a, b| b.alloc.cmp(&a.alloc).then_with(|| a.ext.cmp(&b.ext)));
    v
}

impl Scan {
    pub fn path(&self, id: u32) -> String {
        let mut parts = vec![];
        let mut i = id;
        while i != 0 {
            parts.push(&*self.nodes[i as usize].name);
            i = self.nodes[i as usize].parent;
        }
        let mut p = self.root.clone();
        for part in parts.iter().rev() {
            if !p.ends_with('\\') {
                p.push('\\');
            }
            p.push_str(part);
        }
        p
    }

    pub fn top_files(&self, n: usize) -> Vec<u32> {
        let mut v: Vec<u32> = (0..self.nodes.len() as u32)
            .filter(|&i| !self.nodes[i as usize].is_dir())
            .collect();
        v.sort_by_key(|&i| std::cmp::Reverse(self.nodes[i as usize].alloc));
        v.truncate(n);
        v
    }

    /// スキップで数えていない場所があるか
    pub fn is_partial(&self) -> bool {
        self.issues.iter().any(|i| i.kind != IssueKind::Unreadable)
    }

    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        let f = std::fs::File::create(path).map_err(|e| format!("保存できません: {e}"))?;
        let mut w = std::io::BufWriter::new(f);
        serde_json::to_writer(&mut w, self).map_err(|e| format!("保存できません: {e}"))?;
        std::io::Write::flush(&mut w).map_err(|e| format!("保存できません: {e}"))
    }

    pub fn load(path: &std::path::Path) -> Result<Scan, String> {
        let f = std::fs::File::open(path).map_err(|e| format!("開けません: {e}"))?;
        let s = serde_json::from_reader(std::io::BufReader::new(f))
            .map_err(|e| format!("保存結果として読めません: {e}"))?;
        Self::check(s)
    }

    pub fn from_bytes(b: &[u8]) -> Result<Scan, String> {
        let s = serde_json::from_slice(b).map_err(|e| format!("保存結果として読めません: {e}"))?;
        Self::check(s)
    }

    fn check(s: Scan) -> Result<Scan, String> {
        // 壊れたファイルで範囲外参照や無限ループを起こさないための検査
        let n = s.nodes.len() as u64;
        let ok = n > 0
            && s.nodes.iter().enumerate().all(|(i, x)| {
                (i == 0 || (x.parent as usize) < i)
                    && x.first as u64 + x.count as u64 <= n
                    && (x.count == 0 || x.first as usize > i)
            });
        if ok {
            Ok(s)
        } else {
            Err("保存結果が壊れています".into())
        }
    }
}

pub fn human(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1023.95 && u < 4 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[u])
    }
}

pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim().to_ascii_uppercase();
    let t = t.trim_end_matches('B').trim_end_matches('I');
    let (num, mul) = match t.chars().last() {
        Some('K') => (&t[..t.len() - 1], 1u64 << 10),
        Some('M') => (&t[..t.len() - 1], 1 << 20),
        Some('G') => (&t[..t.len() - 1], 1 << 30),
        Some('T') => (&t[..t.len() - 1], 1 << 40),
        _ => (t, 1),
    };
    match num.trim().parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => Ok((v * mul as f64) as u64),
        _ => Err(format!("サイズの書式が不正です: {s}（例: 500MB, 1.5G）")),
    }
}

pub fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1.5GB").unwrap(), 3 << 29);
        assert_eq!(parse_size("500 mib").unwrap(), 500 << 20);
        assert_eq!(parse_size("0").unwrap(), 0);
        assert!(parse_size("abc").is_err() && parse_size("-1").is_err() && parse_size("").is_err());
        assert_eq!(human(1536), "1.5 KB");
        assert_eq!(commas(1234567), "1,234,567");
    }

    #[test]
    fn tree_totals_and_paths() {
        let mut d = Raw::dir("sub");
        d.add_file("big.bin", 5000, 8192, 1000);
        d.add_file("tiny", 10, 0, 1000);
        d.finish();
        let mut r = Raw::dir("");
        r.children.push(d);
        r.add_file("x.bin", 2000, 4096, 1000);
        r.finish();
        let nodes = flatten(r);
        let s = Scan {
            root: "D:\\".into(),
            method: "walk".into(),
            unix_time: 0,
            elapsed_ms: 0,
            keep_min: 1000,
            volume_used: None,
            hardlink_dups: 0,
            links: None,
            shallow: false,
            note: None,
            exts: vec![],
            issues: vec![],
            nodes,
        };
        assert_eq!(
            (s.nodes[0].size, s.nodes[0].alloc, s.nodes[0].files),
            (7010, 12288, 3)
        );
        assert_eq!(s.path(s.top_files(1)[0]), "D:\\sub\\big.bin");
    }
}
