//! Win32 API の薄いラッパー
use std::io;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::*;
use windows_sys::Win32::System::Threading::*;

pub struct Handle(pub HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

pub fn open(path: &[u16], access: u32, flags: u32) -> io::Result<Handle> {
    debug_assert_eq!(path.last(), Some(&0));
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let h = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            share,
            null(),
            OPEN_EXISTING,
            flags,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(Handle(h))
    }
}

/// この PC の、このユーザーだけが元に戻せる形に暗号化する（DPAPI）
pub fn protect(data: &[u8]) -> io::Result<Vec<u8>> {
    dpapi(data, true)
}

pub fn unprotect(data: &[u8]) -> io::Result<Vec<u8>> {
    dpapi(data, false)
}

fn dpapi(data: &[u8], encrypt: bool) -> io::Result<Vec<u8>> {
    use windows_sys::Win32::Security::Cryptography::*;
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(data.len()).map_err(io::Error::other)?,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut out: CRYPT_INTEGER_BLOB = unsafe { std::mem::zeroed() };
    let flags = CRYPTPROTECT_UI_FORBIDDEN;
    let ok = unsafe {
        if encrypt {
            CryptProtectData(&input, null(), null(), null(), null(), flags, &mut out)
        } else {
            CryptUnprotectData(&input, null_mut(), null(), null(), null(), flags, &mut out)
        }
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
    unsafe { LocalFree(out.pbData as _) };
    Ok(v)
}

/// UNIX 時刻を「2026/12/25 09:43」の形にする
pub fn local_time(unix: u64) -> String {
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    // FILETIME は 1601 年からの 100 ナノ秒単位
    let t = unix
        .saturating_add(11_644_473_600)
        .saturating_mul(10_000_000);
    let ft = FILETIME {
        dwLowDateTime: t as u32,
        dwHighDateTime: (t >> 32) as u32,
    };
    let (mut utc, mut l): (SYSTEMTIME, SYSTEMTIME) = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        FileTimeToSystemTime(&ft, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(null(), &utc, &mut l) != 0
    };
    if !ok {
        return "日時不明".into();
    }
    format!(
        "{}/{:02}/{:02} {:02}:{:02}",
        l.wYear, l.wMonth, l.wDay, l.wHour, l.wMinute
    )
}

pub fn is_admin() -> bool {
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

/// 現在のスレッドの I/O と CPU の優先度を下げる
pub fn background_thread() {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
}

/// 管理者として実行ファイルを起動する。UAC で拒否されたときは false
pub fn run_as_admin(exe: &str, params: &str) -> bool {
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let (op, exe, params) = (wide("runas"), wide(exe), wide(params));
    let r = unsafe {
        ShellExecuteW(
            null_mut(),
            op.as_ptr(),
            exe.as_ptr(),
            params.as_ptr(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    r as isize > 32
}

/// 入力されたパスを絶対パスに整える
pub fn normalize(input: &str) -> Result<String, String> {
    // "D:\" をシェルから渡すと末尾に引用符が残ることがある
    let t = input.trim().trim_matches('"').replace('/', "\\");
    if t.is_empty() {
        return Err("パスが空です".into());
    }
    let b = t.as_bytes();
    if b.len() == 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        return Ok(format!("{}:\\", t[..1].to_ascii_uppercase()));
    }
    let p = std::path::absolute(&t).map_err(|e| format!("パスが不正です: {e}"))?;
    let mut s = p.to_string_lossy().into_owned();
    if let Some(r) = s.strip_prefix(r"\\?\UNC\") {
        s = format!(r"\\{r}");
    } else if let Some(r) = s.strip_prefix(r"\\?\") {
        s = r.to_string();
    }
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    if s.as_bytes().get(1) == Some(&b':') {
        s[..1].make_ascii_uppercase();
    }
    Ok(s)
}

/// 260 文字制限を受けない形式にする
pub fn verbatim(path: &str) -> String {
    match path.strip_prefix(r"\\") {
        Some(rest) => format!(r"\\?\UNC\{rest}"),
        None => format!(r"\\?\{path}"),
    }
}

/// `D:\` の形ならドライブ文字を返す
pub fn drive_root(path: &str) -> Option<char> {
    let b = path.as_bytes();
    (b.len() == 3 && b[0].is_ascii_alphabetic() && &b[1..] == b":\\").then(|| b[0] as char)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum Media {
    Ssd,
    Hdd,
    Unknown,
}

impl Media {
    pub fn label(self) -> &'static str {
        match self {
            Media::Ssd => "SSD",
            Media::Hdd => "HDD",
            Media::Unknown => "不明",
        }
    }
}

/// ストレージの属性を問い合わせ、返ってきたバイト列を渡す。ディスクは読まない
fn storage_property(h: &Handle, id: STORAGE_PROPERTY_ID) -> Option<Vec<u8>> {
    let mut q: STORAGE_PROPERTY_QUERY = unsafe { std::mem::zeroed() };
    q.PropertyId = id;
    q.QueryType = PropertyStandardQuery;
    let mut out = vec![0u8; 1024];
    let mut n = 0;
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            IOCTL_STORAGE_QUERY_PROPERTY,
            &q as *const _ as _,
            size_of_val(&q) as u32,
            out.as_mut_ptr() as _,
            out.len() as u32,
            &mut n,
            null_mut(),
        )
    };
    out.truncate(n as usize);
    (ok != 0).then_some(out)
}

/// STORAGE_DEVICE_DESCRIPTOR から型番を取り出す
fn model_name(d: &[u8]) -> String {
    let text = |at: usize| {
        let off = d
            .get(at..at + 4)
            .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap())) as usize;
        let b = if off == 0 {
            &[]
        } else {
            d.get(off..).unwrap_or(&[])
        };
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        String::from_utf8_lossy(&b[..end]).into_owned()
    };
    // 製造元の欄には、接続方式の名前だけが入っていることがある
    let vendor = text(12);
    let vendor = match vendor.trim() {
        "NVMe" | "ATA" => "",
        v => v,
    };
    let all = format!("{vendor} {}", text(16));
    all.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 種類、接続方式、型番を調べる
pub fn media(letter: char) -> (Media, &'static str, String) {
    let Ok(h) = open(&wide(&format!(r"\\.\{letter}:")), 0, 0) else {
        return (Media::Unknown, "", String::new());
    };
    // STORAGE_DEVICE_DESCRIPTOR の BusType は 28 バイト目
    let desc = storage_property(&h, StorageDeviceProperty).unwrap_or_default();
    let bus = match desc.get(28) {
        Some(3) => "ATA",
        Some(7) => "USB",
        Some(8) => "RAID",
        Some(10) => "SAS",
        Some(11) => "SATA",
        Some(12 | 13) => "SD",
        Some(14 | 15) => "仮想",
        Some(16) => "記憶域",
        Some(17) => "NVMe",
        _ => "",
    };
    // どちらの応答も、8 バイト目が真偽値
    let flag = |id| storage_property(&h, id).and_then(|b| b.get(8).map(|&x| x != 0));
    let media = match flag(StorageDeviceSeekPenaltyProperty) {
        Some(true) => Media::Hdd,
        Some(false) => Media::Ssd,
        None if bus == "NVMe" => Media::Ssd,
        // USB の変換器はシークの有無を返さないことがある。TRIM 対応なら SSD とみなす
        None if flag(StorageDeviceTrimProperty) == Some(true) => Media::Ssd,
        None => Media::Unknown,
    };
    (media, bus, model_name(&desc))
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Drive {
    pub letter: char,
    pub label: String,
    pub fs: String,
    pub media: Media,
    /// 接続方式。分からなければ空
    pub bus: &'static str,
    /// 型番。分からなければ空
    pub model: String,
    pub total: u64,
    pub free: u64,
}

/// ネットワークドライブまたは UNC パスか。相手先への通信は発生しない
pub fn is_network(path: &str) -> bool {
    const DRIVE_REMOTE: u32 = 4;
    match path.as_bytes() {
        [b'\\', b'\\', ..] => true,
        [l, b':', ..] => {
            let root = wide(&format!("{}:\\", *l as char));
            unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
        }
        _ => false,
    }
}

/// ネットワークドライブを除くドライブ文字
pub fn drive_letters() -> Vec<char> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| (b'A' + i) as char)
        .filter(|l| !is_network(&format!("{l}:\\")))
        .collect()
}

/// HDD がスリープ中だと復帰まで待たされるため、別スレッドから呼ぶこと
pub fn drive(letter: char) -> Option<Drive> {
    let root = wide(&format!("{letter}:\\"));
    let (mut label, mut fs) = ([0u16; 261], [0u16; 64]);
    let (mut total, mut free) = (0, 0);
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            null_mut(),
            null_mut(),
            null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        ) != 0
            && GetDiskFreeSpaceExW(root.as_ptr(), null_mut(), &mut total, &mut free) != 0
    };
    let s = |b: &[u16]| {
        String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())])
    };
    if !ok {
        return None;
    }
    let (media, bus, model) = media(letter);
    Some(Drive {
        letter,
        label: s(&label),
        fs: s(&fs),
        media,
        bus,
        model,
        total,
        free,
    })
}

impl Drive {
    /// 「NVMe」「SSD」「HDD」「不明」
    pub fn kind(&self) -> &'static str {
        if self.bus == "NVMe" {
            "NVMe"
        } else {
            self.media.label()
        }
    }

    /// 接続方式を添えた表記。例: 「HDD (SATA)」
    pub fn kind_long(&self) -> String {
        match self.bus {
            "" | "NVMe" => self.kind().into(),
            bus => format!("{} ({bus})", self.kind()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model() {
        let make = |vendor: &[u8], product: &[u8]| {
            let mut d = vec![0u8; 40];
            for (at, text) in [(12, vendor), (16, product)] {
                if !text.is_empty() {
                    let off = (d.len() as u32).to_le_bytes();
                    d[at..at + 4].copy_from_slice(&off);
                    d.extend(text);
                    d.push(0);
                }
            }
            d
        };
        assert_eq!(
            model_name(&make(b"CT500MX5", b"00SSD1  ")),
            "CT500MX5 00SSD1"
        );
        assert_eq!(
            model_name(&make(b"NVMe    ", b"WD_BLACK SN770 1TB")),
            "WD_BLACK SN770 1TB"
        );
        assert_eq!(model_name(&make(b"", b"WDC  WDS100T")), "WDC WDS100T");
        assert_eq!(model_name(&[]), "");
    }

    #[test]
    fn paths() {
        assert_eq!(normalize("d:").unwrap(), "D:\\");
        assert_eq!(normalize("d:\"").unwrap(), "D:\\");
        assert_eq!(normalize("D:/a/b/").unwrap(), "D:\\a\\b");
        assert_eq!(verbatim(r"\\srv\share"), r"\\?\UNC\srv\share");
        assert_eq!(drive_root("D:\\"), Some('D'));
        assert_eq!(drive_root("D:\\a"), None);
        assert!(normalize(" ").is_err());
        assert!(is_network(r"\\srv\share"));
        assert!(!is_network("C:\\"));
    }
}
