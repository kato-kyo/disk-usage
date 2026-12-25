//! NTFS の管理表 (MFT) をボリュームから直接読む方式。管理者権限が必要。
use crate::links::RawLink;
use crate::model::*;
use crate::scan::{Options, Progress};
use crate::walk::{NAME_SURROGATE, Output};
use crate::win;
use std::io;
use std::ptr::null_mut;
use std::sync::atomic::Ordering::Relaxed;
use windows_sys::Win32::Foundation::{GENERIC_READ, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{FILE_BEGIN, ReadFile, SetFilePointerEx};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER};

/// (先頭クラスタ, クラスタ数) の並び
type Runs = Vec<(u64, u64)>;
const CHUNK: usize = 4 << 20;
const REF_MASK: u64 = 0xFFFF_FFFF_FFFF;
const NONE: u32 = u32::MAX;
const ROOT: usize = 5;
/// $BadClus はボリュームと同じ大きさの疎なストリームを持つため除外する
const BAD_CLUS: usize = 8;

fn u16at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn u64at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// セクタ末尾の 2 バイトを元に戻す。書き込み途中の壊れたレコードなら false
fn fixup(rec: &mut [u8]) -> bool {
    let (Some(off), Some(cnt)) = (u16at(rec, 4), u16at(rec, 6)) else {
        return false;
    };
    let (off, cnt) = (off as usize, cnt as usize);
    if &rec[..4] != b"FILE" || cnt != rec.len() / 512 + 1 || off + cnt * 2 > rec.len() {
        return false;
    }
    for i in 1..cnt {
        let end = i * 512 - 2;
        if rec[end..end + 2] != rec[off..off + 2] {
            return false;
        }
        rec.copy_within(off + i * 2..off + i * 2 + 2, end);
    }
    true
}

/// データの配置を (先頭クラスタ, クラスタ数) に展開する。疎な部分は None
fn decode_runs(b: &[u8]) -> Option<Vec<(Option<u64>, u64)>> {
    let (mut out, mut i, mut lcn) = (vec![], 0, 0i64);
    loop {
        let h = *b.get(i)?;
        if h == 0 {
            return Some(out);
        }
        let (nl, no) = ((h & 15) as usize, (h >> 4) as usize);
        if nl == 0 || nl > 8 || no > 8 {
            return None;
        }
        let f = b.get(i + 1..i + 1 + nl + no)?;
        let len = f[..nl].iter().rev().fold(0u64, |a, &x| a << 8 | x as u64);
        if no == 0 {
            out.push((None, len));
        } else {
            let sign = if f[nl + no - 1] & 0x80 != 0 { -1i64 } else { 0 };
            lcn = lcn.checked_add(f[nl..].iter().rev().fold(sign, |a, &x| a << 8 | x as i64))?;
            out.push((Some(u64::try_from(lcn).ok()?), len));
        }
        i += 1 + nl + no;
    }
}

struct Attrs<'a>(&'a [u8]);
impl<'a> Iterator for Attrs<'a> {
    type Item = (u32, &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        let ty = u32at(self.0, 0)?;
        let len = u32at(self.0, 4)? as usize;
        if ty == u32::MAX || len < 24 || len > self.0.len() {
            return None;
        }
        let (a, rest) = self.0.split_at(len);
        self.0 = rest;
        Some((ty, a))
    }
}

fn attrs(rec: &[u8]) -> Attrs<'_> {
    Attrs(
        u16at(rec, 0x14)
            .and_then(|o| rec.get(o as usize..))
            .unwrap_or(&[]),
    )
}

fn resident(a: &[u8]) -> Option<&[u8]> {
    if a[8] != 0 {
        return None;
    }
    let off = u16at(a, 0x14)? as usize;
    a.get(off..off + u32at(a, 0x10)? as usize)
}

#[derive(Clone, Copy)]
struct Rec {
    size: u64,
    alloc: u64,
    parent: u32,
    name_at: u32,
    name_len: u16,
    used: bool,
    dir: bool,
    link: bool,
}
const EMPTY: Rec = Rec {
    size: 0,
    alloc: 0,
    parent: NONE,
    name_at: 0,
    name_len: 0,
    used: false,
    dir: false,
    link: false,
};

struct Table {
    recs: Vec<Rec>,
    names: String,
    /// 2 つ目以降のハードリンクの (レコード番号, 親フォルダ)
    links: Vec<(u32, u32)>,
    /// 書き込みの途中などで読めなかったレコード数
    torn: u64,
}

impl Table {
    fn new(n: usize) -> Self {
        Table {
            recs: vec![EMPTY; n],
            names: String::new(),
            links: vec![],
            torn: 0,
        }
    }

    fn add(&mut self, idx: usize, rec: &mut [u8]) -> Option<()> {
        if !fixup(rec) {
            self.torn += rec.starts_with(b"FILE") as u64;
            return None;
        }
        let flags = u16at(rec, 0x16)?;
        if flags & 1 == 0 || idx == BAD_CLUS {
            return None;
        }
        // 1 レコードに収まらないファイルは、拡張レコードの内容を本体へ足し込む
        // （レコード 0 を指す参照もあるため、番号だけでなく参照全体で判定する）
        let base = u64at(rec, 0x20)?;
        let target = if base == 0 {
            idx
        } else {
            (base & REF_MASK) as usize
        };
        let r = self.recs.get_mut(target)?;
        if base == 0 {
            r.used = true;
            r.dir = flags & 2 != 0;
        }
        for (ty, a) in attrs(rec) {
            match ty {
                0x30 => {
                    let Some(v) = resident(a) else { continue };
                    let (Some(p), Some(&n), Some(&ns)) = (u64at(v, 0), v.get(0x40), v.get(0x41))
                    else {
                        continue;
                    };
                    let Some(raw) = v.get(0x42..0x42 + n as usize * 2) else {
                        continue;
                    };
                    if ns == 2 {
                        continue; // 8.3 形式の別名
                    }
                    if r.parent != NONE {
                        self.links.push((target as u32, (p & REF_MASK) as u32));
                        continue;
                    }
                    let at = self.names.len();
                    let units = raw
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_le_bytes(*c));
                    self.names.extend(
                        char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)),
                    );
                    r.parent = (p & REF_MASK) as u32;
                    r.name_at = u32::try_from(at).ok()?;
                    r.name_len = (self.names.len() - at) as u16;
                }
                // 0x80 はデータ、0xA0 はフォルダの索引。別名ストリームも占有量には含める
                0x80 | 0xA0 => {
                    let unnamed = ty == 0x80 && a[9] == 0;
                    if a[8] == 0 {
                        if unnamed {
                            r.size = u32at(a, 0x10)? as u64;
                        }
                    } else if u64at(a, 0x10)? == 0 {
                        let packed = u16at(a, 0xC)? & 0x8001 != 0 && u16at(a, 0x20)? >= 0x48;
                        r.alloc += u64at(a, if packed { 0x40 } else { 0x28 })?;
                        if unnamed {
                            r.size = u64at(a, 0x30)?;
                        }
                    }
                }
                0xC0 => {
                    if let Some(tag) = resident(a).and_then(|v| u32at(v, 0)) {
                        r.link = tag & NAME_SURROGATE != 0;
                    }
                }
                _ => {}
            }
        }
        Some(())
    }

    fn name(&self, r: &Rec) -> &str {
        &self.names[r.name_at as usize..r.name_at as usize + r.name_len as usize]
    }

    fn raw_links(&self) -> Vec<RawLink> {
        let one = |&(i, other): &(u32, u32)| {
            let r = &self.recs[i as usize];
            RawLink {
                file: i as u64,
                counted: r.parent,
                other,
                alloc: r.alloc,
            }
        };
        self.links.iter().map(one).collect()
    }

    fn build(&self, root_name: &str, keep_min: u64) -> (Raw, ExtMap) {
        // 親ごとの子を 1 本の配列に並べる
        let n = self.recs.len();
        let valid = |i: usize, r: &Rec| r.used && i != ROOT && (r.parent as usize) < n;
        let mut start = vec![0u32; n + 1];
        for (i, r) in self.recs.iter().enumerate() {
            if valid(i, r) {
                start[r.parent as usize + 1] += 1;
            }
        }
        for i in 0..n {
            start[i + 1] += start[i];
        }
        let mut pos = start.clone();
        let mut kids = vec![0u32; start[n] as usize];
        for (i, r) in self.recs.iter().enumerate() {
            if valid(i, r) {
                kids[pos[r.parent as usize] as usize] = i as u32;
                pos[r.parent as usize] += 1;
            }
        }
        drop(pos);

        struct B<'a> {
            t: &'a Table,
            start: &'a [u32],
            kids: &'a [u32],
            keep: u64,
            exts: ExtMap,
        }
        fn go(b: &mut B, i: usize, name: &str) -> Raw {
            let mut node = Raw::dir(name);
            node.alloc = b.t.recs[i].alloc;
            node.key = i as u32;
            let kids = b.kids;
            for &k in &kids[b.start[i] as usize..b.start[i + 1] as usize] {
                let r = b.t.recs[k as usize];
                let t = b.t;
                let name = t.name(&r);
                if r.dir && r.link {
                    node.children.push(Raw {
                        name: name.into(),
                        flags: DIR | LINK,
                        ..Default::default()
                    });
                } else if r.dir {
                    let c = go(b, k as usize, name);
                    node.children.push(c);
                } else {
                    add_ext(&mut b.exts, name, r.size, r.alloc);
                    node.add_file(name, r.size, r.alloc, b.keep);
                }
            }
            node.finish();
            node
        }
        let mut b = B {
            t: self,
            start: &start,
            kids: &kids,
            keep: keep_min,
            exts: ExtMap::new(),
        };
        let raw = go(&mut b, ROOT, root_name);
        (raw, b.exts)
    }
}

struct Volume {
    h: win::Handle,
    cluster: u64,
}

impl Volume {
    fn read(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let h: HANDLE = self.h.0;
        let mut n = 0;
        let ok = unsafe {
            SetFilePointerEx(h, offset as i64, null_mut(), FILE_BEGIN) != 0
                && ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, &mut n, null_mut()) != 0
        };
        if !ok {
            Err(io::Error::last_os_error())
        } else if n as usize != buf.len() {
            Err(io::ErrorKind::UnexpectedEof.into())
        } else {
            Ok(())
        }
    }

    /// クラスタ配置に従って `offset` から読む。クラスタ境界に揃えて読み出す
    fn read_mapped(&self, runs: &[(u64, u64)], offset: u64, len: usize) -> Option<Vec<u8>> {
        let c = self.cluster;
        let mut out = vec![];
        for vcn in offset / c..(offset + len as u64).div_ceil(c) {
            let mut v = vcn;
            let lcn = runs.iter().find_map(|&(l, n)| {
                if v < n {
                    Some(l + v)
                } else {
                    v -= n;
                    None
                }
            })?;
            let mut b = vec![0; c as usize];
            self.read(lcn * c, &mut b).ok()?;
            out.extend(b);
        }
        let skip = (offset % c) as usize;
        Some(out[skip..skip + len].to_vec())
    }
}

/// レコード内の $DATA から MFT 自身の配置を (開始 VCN, 配置) で取り出す
fn mft_runs(rec: &[u8]) -> Option<Vec<(u64, Runs)>> {
    let mut out = vec![];
    for (ty, a) in attrs(rec) {
        if ty == 0x80 && a[8] != 0 && a[9] == 0 {
            let runs = decode_runs(a.get(u16at(a, 0x20)? as usize..)?)?;
            out.push((
                u64at(a, 0x10)?,
                runs.into_iter()
                    .map(|(l, n)| Some((l?, n)))
                    .collect::<Option<_>>()?,
            ));
        }
    }
    Some(out)
}

fn locate_mft(vol: &Volume, start: u64, rec_size: usize, need: u64) -> Option<Vec<(u64, u64)>> {
    let c = vol.cluster;
    let mut buf = vec![0; (rec_size as u64).next_multiple_of(c) as usize];
    vol.read(start * c, &mut buf).ok()?;
    buf.truncate(rec_size);
    if !fixup(&mut buf) {
        return None;
    }
    let mut parts = mft_runs(&buf)?;
    parts.sort_by_key(|p| p.0);
    let mut runs: Vec<(u64, u64)> = parts.into_iter().flat_map(|p| p.1).collect();
    let covered = |r: &[(u64, u64)]| r.iter().map(|x| x.1 * c).sum::<u64>();
    if covered(&runs) >= need {
        return Some(runs);
    }
    // 断片化が激しい MFT は、配置の続きが別レコードにある
    let (_, list) = attrs(&buf).find(|(t, _)| *t == 0x20)?;
    let list = match resident(list) {
        Some(v) => v.to_vec(),
        None => {
            let r: Option<Vec<_>> = decode_runs(list.get(u16at(list, 0x20)? as usize..)?)?
                .into_iter()
                .map(|(l, n)| Some((l?, n)))
                .collect();
            vol.read_mapped(
                &r?,
                0,
                usize::try_from(u64at(list, 0x30)?)
                    .ok()
                    .filter(|&n| n < 16 << 20)?,
            )?
        }
    };
    let (mut ext, mut at) = (vec![], 0);
    while let (Some(ty), Some(len)) = (u32at(&list, at), u16at(&list, at + 4)) {
        if len < 26 {
            break;
        }
        if ty == 0x80 {
            ext.push((u64at(&list, at + 8)?, u64at(&list, at + 16)? & REF_MASK));
        }
        at += len as usize;
    }
    ext.sort();
    ext.dedup_by_key(|x| x.1);
    for (_, n) in ext.into_iter().filter(|x| x.1 != 0) {
        let mut rec = vol.read_mapped(&runs, n * rec_size as u64, rec_size)?;
        if !fixup(&mut rec) {
            return None;
        }
        for (vcn, part) in mft_runs(&rec)? {
            if vcn != runs.iter().map(|r| r.1).sum::<u64>() {
                return None;
            }
            runs.extend(part);
        }
    }
    (covered(&runs) >= need).then_some(runs)
}

pub fn scan(letter: char, opt: &Options, prog: &Progress) -> Result<Output, String> {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn_scoped(s, || {
                if !opt.full_speed {
                    win::background_thread();
                }
                scan_inner(letter, opt, prog)
            })
            .map_err(|e| e.to_string())?
            .join()
            .unwrap_or_else(|_| Err("MFT の解析中に異常終了しました".into()))
    })
}

fn scan_inner(letter: char, opt: &Options, prog: &Progress) -> Result<Output, String> {
    let err = |e: io::Error| format!("ドライブ {letter}: を直接読めません: {e}");
    let h = win::open(&win::wide(&format!(r"\\.\{letter}:")), GENERIC_READ, 0).map_err(err)?;
    let mut d: NTFS_VOLUME_DATA_BUFFER = unsafe { std::mem::zeroed() };
    let mut n = 0;
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            FSCTL_GET_NTFS_VOLUME_DATA,
            std::ptr::null(),
            0,
            &mut d as *mut _ as _,
            size_of_val(&d) as u32,
            &mut n,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(err(io::Error::last_os_error()));
    }
    let rec_size = d.BytesPerFileRecordSegment as usize;
    let total = d.MftValidDataLength as u64;
    if !(512..=65536).contains(&rec_size) || !rec_size.is_multiple_of(512) || d.BytesPerCluster == 0
    {
        return Err("未対応の NTFS 形式です".into());
    }
    let vol = Volume {
        h,
        cluster: d.BytesPerCluster as u64,
    };
    let runs = locate_mft(&vol, d.MftStartLcn as u64, rec_size, total)
        .ok_or("MFT の配置を特定できません")?;

    let mut table = Table::new((total / rec_size as u64) as usize);
    let mut buf = vec![0u8; CHUNK.next_multiple_of(vol.cluster as usize)];
    let (mut carry, mut idx, mut done) = (Vec::<u8>::new(), 0usize, 0u64);
    prog.set_current("MFT を読み取り中");
    'read: for (lcn, len) in runs {
        let (mut off, end) = (lcn * vol.cluster, (lcn + len) * vol.cluster);
        while off < end {
            if done >= total {
                break 'read;
            }
            if prog.cancelled() {
                return Err("中止しました".into());
            }
            let n = ((end - off) as usize).min(buf.len());
            vol.read(off, &mut buf[..n]).map_err(err)?;
            off += n as u64;
            done += n as u64;
            let mut data = &mut buf[..n];
            if !carry.is_empty() {
                // クラスタがレコードより小さいとき、レコードが断片をまたぐ
                let take = (rec_size - carry.len()).min(data.len());
                let (a, b) = data.split_at_mut(take);
                carry.extend_from_slice(a);
                data = b;
                if carry.len() == rec_size {
                    table.add(idx, &mut carry);
                    idx += 1;
                    carry.clear();
                }
            }
            let mut it = data.chunks_exact_mut(rec_size);
            for rec in it.by_ref() {
                table.add(idx, rec);
                idx += 1;
            }
            carry.extend_from_slice(it.into_remainder());
            prog.permille
                .store((done * 1000 / total.max(1)).min(1000), Relaxed);
            prog.files.store(idx as u64, Relaxed);
        }
    }
    prog.set_current("集計中");
    let mut issues = vec![];
    if table.torn > 0 {
        issues.push(Issue {
            path: format!("{letter}:\\$MFT"),
            kind: IssueKind::Unreadable,
            detail: format!("更新中などで読めないレコードが {} 件", commas(table.torn)),
        });
    }
    let (root, exts) = table.build(&format!("{letter}:\\"), opt.keep_min);
    prog.files.store(root.files, Relaxed);
    prog.bytes.store(root.alloc, Relaxed);
    Ok(Output {
        root,
        exts,
        issues,
        links: table.raw_links(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(b: &mut [u8], at: usize, v: &[u8]) {
        b[at..at + v.len()].copy_from_slice(v);
    }

    fn res_attr(ty: u32, v: &[u8]) -> Vec<u8> {
        let mut a = vec![0; (24 + v.len()).next_multiple_of(8)];
        let len = a.len() as u32;
        put(&mut a, 0, &ty.to_le_bytes());
        put(&mut a, 4, &len.to_le_bytes());
        put(&mut a, 0x10, &(v.len() as u32).to_le_bytes());
        put(&mut a, 0x14, &24u16.to_le_bytes());
        put(&mut a, 24, v);
        a
    }

    fn name_attr(parent: u64, ns: u8, name: &str) -> Vec<u8> {
        let mut v = vec![0; 0x42];
        put(&mut v, 0, &(parent | 7 << 48).to_le_bytes());
        v[0x40] = name.encode_utf16().count() as u8;
        v[0x41] = ns;
        v.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        res_attr(0x30, &v)
    }

    fn data_attr(vcn: u64, alloc: u64, real: u64, packed: Option<u64>) -> Vec<u8> {
        let mut a = vec![0; 0x50];
        put(&mut a, 0, &0x80u32.to_le_bytes());
        put(&mut a, 4, &0x50u32.to_le_bytes());
        a[8] = 1;
        put(&mut a, 0x10, &vcn.to_le_bytes());
        put(&mut a, 0x20, &0x48u16.to_le_bytes());
        put(&mut a, 0x28, &alloc.to_le_bytes());
        put(&mut a, 0x30, &real.to_le_bytes());
        if let Some(p) = packed {
            put(&mut a, 0xC, &0x8000u16.to_le_bytes());
            put(&mut a, 0x40, &p.to_le_bytes());
        }
        a
    }

    /// セクタ末尾を退避した、ディスク上と同じ形のレコードを作る
    fn record(flags: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0; 1024];
        put(&mut r, 0, b"FILE");
        put(&mut r, 4, &0x30u16.to_le_bytes());
        put(&mut r, 6, &3u16.to_le_bytes());
        put(&mut r, 0x14, &0x38u16.to_le_bytes());
        put(&mut r, 0x16, &flags.to_le_bytes());
        put(&mut r, 0x20, &base.to_le_bytes());
        let mut at = 0x38;
        for a in attrs {
            put(&mut r, at, a);
            at += a.len();
        }
        put(&mut r, at, &u32::MAX.to_le_bytes());
        put(&mut r, 0x30, &[0xAB, 0xCD]);
        for i in 1..3 {
            r.copy_within(i * 512 - 2..i * 512, 0x30 + i * 2);
            put(&mut r, i * 512 - 2, &[0xAB, 0xCD]);
        }
        r
    }

    #[test]
    fn runs() {
        // 0x18 クラスタ @0x5634、続いて -0x10 の位置に 8、疎な 4
        let b = [0x21, 0x18, 0x34, 0x56, 0x11, 0x08, 0xF0, 0x01, 0x04, 0x00];
        assert_eq!(
            decode_runs(&b).unwrap(),
            [(Some(0x5634), 0x18), (Some(0x5624), 8), (None, 4)]
        );
        assert!(decode_runs(&[0x21, 0x18]).is_none());
        assert!(
            decode_runs(&[0x11, 0x01, 0xF0, 0]).is_none(),
            "負の位置は不正"
        );
    }

    #[test]
    fn torn_record_is_rejected() {
        let mut r = record(1, 0, &[]);
        r[510] ^= 1;
        assert!(!fixup(&mut r));
    }

    #[test]
    fn table() {
        let mut t = Table::new(32);
        t.add(5, &mut record(3, 0, &[name_attr(5, 3, ".")]));
        t.add(20, &mut record(3, 0, &[name_attr(5, 1, "フォルダ")]));
        // 8.3 名は無視し、2 つ目の長い名前はハードリンクとして数えない
        t.add(
            21,
            &mut record(
                1,
                0,
                &[
                    name_attr(20, 2, "MOVIE~1.MP4"),
                    name_attr(20, 1, "movie long.MP4"),
                    name_attr(5, 1, "link.mp4"),
                    data_attr(0, 8192, 5000, None),
                ],
            ),
        );
        // 疎なファイルは実際の割り当て量を使う
        t.add(
            22,
            &mut record(
                1,
                0,
                &[
                    name_attr(20, 1, "sparse.vhdx"),
                    data_attr(0, 1 << 30, 1 << 30, Some(4096)),
                ],
            ),
        );
        // データが拡張レコードにある場合。続きの断片 (VCN != 0) は足さない
        t.add(24, &mut record(1, 23, &[data_attr(0, 40960, 40000, None)]));
        t.add(25, &mut record(1, 23, &[data_attr(10, 999, 999, None)]));
        t.add(23, &mut record(1, 0, &[name_attr(5, 1, "frag.bin")]));
        // 削除済みと常駐データ
        t.add(
            26,
            &mut record(
                0,
                0,
                &[name_attr(5, 1, "deleted"), data_attr(0, 1, 1, None)],
            ),
        );
        t.add(
            27,
            &mut record(
                1,
                0,
                &[name_attr(5, 1, "tiny.txt"), res_attr(0x80, b"hello")],
            ),
        );
        let (raw, exts) = t.build("X:\\", 0);
        assert_eq!(raw.files, 4);
        assert_eq!(raw.size, 5000 + (1 << 30) + 40000 + 5);
        assert_eq!(raw.alloc, 8192 + 4096 + 40960);
        let l = t.raw_links();
        assert_eq!(l.len(), 1);
        assert_eq!(
            (l[0].file, l[0].counted, l[0].other, l[0].alloc),
            (21, 20, 5, 8192)
        );
        assert_eq!(exts["mp4"], (1, 5000, 8192));
        let dir = raw
            .children
            .iter()
            .find(|c| &*c.name == "フォルダ")
            .unwrap();
        assert_eq!((dir.files, dir.alloc), (2, 12288));
    }
}
