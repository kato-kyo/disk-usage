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

pub fn media(letter: char) -> Media {
    let Ok(h) = open(&wide(&format!(r"\\.\{letter}:")), 0, 0) else {
        return Media::Unknown;
    };
    let mut q: STORAGE_PROPERTY_QUERY = unsafe { std::mem::zeroed() };
    q.PropertyId = StorageDeviceSeekPenaltyProperty;
    q.QueryType = PropertyStandardQuery;
    let mut d: DEVICE_SEEK_PENALTY_DESCRIPTOR = unsafe { std::mem::zeroed() };
    let mut n = 0;
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            IOCTL_STORAGE_QUERY_PROPERTY,
            &q as *const _ as _,
            size_of_val(&q) as u32,
            &mut d as *mut _ as _,
            size_of_val(&d) as u32,
            &mut n,
            null_mut(),
        )
    };
    if ok == 0 || (n as usize) < size_of_val(&d) {
        Media::Unknown
    } else if d.IncursSeekPenalty as u8 != 0 {
        Media::Hdd
    } else {
        Media::Ssd
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Drive {
    pub letter: char,
    pub label: String,
    pub fs: String,
    pub media: Media,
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
    ok.then(|| Drive {
        letter,
        label: s(&label),
        fs: s(&fs),
        media: media(letter),
        total,
        free,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
