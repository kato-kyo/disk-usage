//! ハードリンクで中身を共有している量の計算。
//! 共有しているファイルは、片方を消しても容量が空かない
use crate::model::{Node, Scan};
use std::collections::HashMap;

/// 走査中に見つけた 2 つ目以降のリンク。フォルダは `Raw::key` で表す
#[derive(Clone, Copy, Debug)]
pub struct RawLink {
    pub file: u64,
    /// 容量を計上したフォルダ
    pub counted: u32,
    pub other: u32,
    pub alloc: u64,
}

/// (容量を計上したフォルダ, 共有先のフォルダ, 量)
pub type Link = (u32, u32, u64);

/// どちらも含む、いちばん近いフォルダ。親の番号は必ず子より小さい
fn common(nodes: &[Node], mut a: u32, mut b: u32) -> u32 {
    while a != b {
        if a > b {
            a = nodes[a as usize].parent;
        } else {
            b = nodes[b as usize].parent;
        }
    }
    a
}

/// 各フォルダの `shared` を埋め、共有先の一覧を返す
pub fn apply(nodes: &mut [Node], keys: &HashMap<u32, u32>, mut raw: Vec<RawLink>) -> Vec<Link> {
    raw.sort_unstable_by_key(|l| l.file);
    // 計上した場所から、全リンクを含むフォルダの手前までが「外と共有している」範囲になる。
    // 端の 2 か所にだけ印を付け、あとで子から親へ足し上げる
    let mut diff = vec![0i64; nodes.len()];
    let mut pairs: HashMap<(u32, u32), u64> = HashMap::new();
    for group in raw.chunk_by(|a, b| a.file == b.file) {
        let Some(&from) = keys.get(&group[0].counted) else {
            continue;
        };
        let mut top = from;
        for l in group {
            let Some(&to) = keys.get(&l.other) else {
                continue;
            };
            top = common(nodes, top, to);
            if to != from {
                *pairs.entry((from, to)).or_default() += l.alloc;
            }
        }
        diff[from as usize] += group[0].alloc as i64;
        diff[top as usize] -= group[0].alloc as i64;
    }
    for i in (0..nodes.len()).rev() {
        nodes[i].shared = (diff[i].max(0) as u64).min(nodes[i].alloc);
        if i > 0 {
            diff[nodes[i].parent as usize] += diff[i];
        }
    }
    let mut out: Vec<Link> = pairs.into_iter().map(|((a, b), n)| (a, b, n)).collect();
    out.sort_unstable();
    out
}

impl Scan {
    /// 消したときに空く見込み。共有先を調べていない古い結果では None
    pub fn freeable(&self, id: u32) -> Option<u64> {
        self.links.as_ref()?;
        let n = &self.nodes[id as usize];
        Some(n.alloc - n.shared.min(n.alloc))
    }

    /// 範囲外に共有先がありうるなら false
    pub fn sees_all_links(&self) -> bool {
        self.volume_used.is_some() && !self.is_partial()
    }

    pub fn freeable_text(&self, id: u32) -> String {
        match self.freeable(id) {
            None => "不明".into(),
            Some(n) if self.sees_all_links() => crate::model::human(n),
            Some(n) => format!("最大 {}", crate::model::human(n)),
        }
    }

    fn within(&self, mut id: u32, dir: u32) -> bool {
        while id > dir {
            id = self.nodes[id as usize].parent;
        }
        id == dir
    }

    /// 共有先を大きい順に返す。細かすぎないよう、分岐から 2 階層下でまとめる
    pub fn shared_with(&self, dir: u32) -> Vec<(u32, u64)> {
        let mut sum: HashMap<u32, u64> = HashMap::new();
        for &(from, to, n) in self.links.iter().flatten() {
            // 容量をどちら側に計上したかは調べた順で決まるので、両方の向きを見る
            let to = match (self.within(from, dir), self.within(to, dir)) {
                (true, false) => to,
                (false, true) => from,
                _ => continue,
            };
            let top = common(&self.nodes, dir, to);
            let mut chain = vec![to];
            while let Some(&i) = chain.last().filter(|i| **i != top) {
                chain.push(self.nodes[i as usize].parent);
            }
            let at = chain.len().saturating_sub(3);
            *sum.entry(chain[at]).or_default() += n;
        }
        let mut v: Vec<_> = sum.into_iter().collect();
        v.sort_unstable_by_key(|x| (std::cmp::Reverse(x.1), x.0));
        v
    }
}
