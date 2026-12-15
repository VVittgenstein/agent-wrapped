use std::borrow::Cow;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};

fn nonempty_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(home) = nonempty_path("USERPROFILE") {
        return Some(home);
    }
    nonempty_path("HOME")
}

pub(crate) fn env_path(key: &str) -> Option<PathBuf> {
    let value = nonempty_path(key)?;
    match value.to_str() {
        Some(s) => (!s.trim().is_empty()).then(|| PathBuf::from(s.trim())),
        None => Some(value),
    }
}

pub(super) fn default_cache_dir() -> Option<PathBuf> {
    cache_dir_from(nonempty_path)
}

fn cache_dir_from(get: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    #[cfg(windows)]
    let dir = get("LOCALAPPDATA")?.join("wrapped").join("cache");
    #[cfg(target_os = "macos")]
    let dir = get("HOME")?.join("Library/Caches/wrapped");
    #[cfg(all(unix, not(target_os = "macos")))]
    let dir = get("XDG_CACHE_HOME")
        .filter(|base| base.is_absolute())
        .or_else(|| get("HOME").map(|home| home.join(".cache")))?
        .join("wrapped");
    Some(dir)
}

// Keep the original UTF-8 cache keys. A NUL cannot occur in a real filename.
pub(crate) fn path_key(path: &Path) -> Cow<'_, str> {
    match path.to_str() {
        Some(s) => Cow::Borrowed(s),
        None => Cow::Owned(format!("\0{:x?}", path.as_os_str().as_encoded_bytes())),
    }
}

// Windows installations often relocate fixed data paths with junctions. Keep
// DirEntry::file_type for discovered children so recursion never follows them.
pub(crate) fn fixed_metadata(path: &Path) -> io::Result<Metadata> {
    #[cfg(windows)]
    {
        fs::metadata(path)
    }
    #[cfg(unix)]
    {
        fs::symlink_metadata(path)
    }
}

pub(crate) fn is_dir(path: &Path) -> bool {
    fixed_metadata(path).is_ok_and(|m| m.is_dir())
}

pub(crate) fn is_file(path: &Path) -> bool {
    fixed_metadata(path).is_ok_and(|m| m.is_file())
}

// Use only for fixed subdirectories. DirEntry::file_type already checks discovered children.
pub(crate) fn read_dir(path: &Path) -> io::Result<fs::ReadDir> {
    #[cfg(unix)]
    if !is_dir(path) {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    fs::read_dir(path)
}

// All three binary caches store unsigned FILETIME ticks, including on Unix.
const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;

#[inline]
pub(crate) fn mtime_100ns(meta: &Metadata) -> u64 {
    #[cfg(windows)]
    {
        meta.last_write_time()
    }
    #[cfg(unix)]
    {
        let ticks = i128::from(UNIX_EPOCH_TICKS)
            + i128::from(meta.mtime()) * 10_000_000
            + i128::from(meta.mtime_nsec()) / 100;
        ticks.clamp(0, i128::from(u64::MAX)) as u64
    }
}

pub(crate) fn mtime_unix_ms(ticks: u64) -> Option<i64> {
    let elapsed = ticks.checked_sub(UNIX_EPOCH_TICKS)?;
    (elapsed != 0).then_some((elapsed / 10_000) as i64)
}

#[inline]
fn open_read(path: &Path, sequential: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
        if sequential {
            options.custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
        }
    }
    #[cfg(unix)]
    {
        let _ = sequential;
        // Avoid following a replaced leaf or blocking on a FIFO during discovery.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path)
}

#[inline]
pub(crate) fn open_shared_read(path: &Path) -> io::Result<File> {
    open_read(path, false)
}

#[inline]
pub(crate) fn open_shared_seq(path: &Path) -> io::Result<File> {
    open_read(path, true)
}

pub(crate) fn read_shared_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = open_shared_seq(path)?;
    let len = file.metadata()?.len() as usize;
    let mut buf = Vec::with_capacity(len);
    if file.read_to_end(&mut buf)? < len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(buf)
}

#[inline]
pub(crate) fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    loop {
        #[cfg(windows)]
        let result = file.seek_read(buf, offset);
        #[cfg(unix)]
        let result = file.read_at(buf, offset);
        match result {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

#[inline]
pub(crate) fn read_exact_at_offset(file: &File, mut buf: &mut [u8], mut offset: u64) -> bool {
    while !buf.is_empty() {
        match read_at(file, buf, offset) {
            Ok(0) | Err(_) => return false,
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
        }
    }
    true
}

pub(crate) fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

fn private_dir_builder() -> fs::DirBuilder {
    #[cfg(unix)]
    {
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    }
    #[cfg(windows)]
    fs::DirBuilder::new()
}

fn unique_temp<T>(mut create: impl FnMut(&str) -> io::Result<T>) -> io::Result<T> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..64 {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let suffix = format!("tmp.{}.{id}", std::process::id());
        match create(&suffix) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            result => return result,
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

pub(crate) fn write_cache(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        private_dir_builder().recursive(true).create(parent)?;
        #[cfg(unix)]
        if !is_dir(parent) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    let (temp, mut file) = unique_temp(|suffix| {
        let temp = path.with_extension(suffix);
        create_private_file(&temp).map(|f| (temp, f))
    })?;
    let result = write(&mut file);
    drop(file);
    // Never fall back to copying over a live cache. Other readers may still hold it.
    let result = result.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub(crate) struct PrivateDir(PathBuf);

impl PrivateDir {
    pub(crate) fn new() -> io::Result<Self> {
        let base = std::env::temp_dir();
        if !base.is_absolute() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // SQLite's NOFOLLOW must also work below macOS's /var -> /private/var.
        #[cfg(unix)]
        let base = fs::canonicalize(base)?;
        #[cfg(unix)]
        {
            // A shared temporary directory must prevent other users from renaming our child.
            let meta = fs::metadata(&base)?;
            // SAFETY: geteuid has no arguments or preconditions.
            if (meta.uid() != 0 && meta.uid() != unsafe { libc::geteuid() })
                || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        unique_temp(|suffix| {
            let dir = base.join(format!("wrapped-{suffix}"));
            private_dir_builder().create(&dir)?;
            Ok(Self(dir))
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
pub(crate) fn normalize_workspace_path(path: &str) -> Option<String> {
    use std::path::Component;
    let path = Path::new(path);
    let mut result = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        std::env::current_dir().ok()?
    };
    // Workspaces may no longer exist. Normalize lexically without following links.
    for component in path.components() {
        match component {
            Component::Normal(name) => result.push(name),
            Component::ParentDir => {
                result.pop();
            }
            _ => {}
        }
    }
    result.into_os_string().into_string().ok()
}

#[cfg(windows)]
pub(crate) fn normalize_workspace_path(path: &str) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::GetFullPathNameW;
    let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
    let resolve = |buf: &mut [u16]| {
        // SAFETY: wide is terminated, buf has the supplied capacity, file part is optional.
        unsafe {
            GetFullPathNameW(
                wide.as_ptr(),
                buf.len() as u32,
                buf.as_mut_ptr(),
                std::ptr::null_mut(),
            ) as usize
        }
    };
    let mut buf = [0u16; 520];
    let len = resolve(&mut buf);
    let resolved = if len >= buf.len() {
        let mut heap = vec![0u16; len + 2];
        let n = resolve(&mut heap);
        if n == 0 || n >= heap.len() {
            return None;
        }
        String::from_utf16(&heap[..n]).ok()?
    } else if len != 0 {
        String::from_utf16(&buf[..len]).ok()?
    } else {
        return None;
    };
    Some(resolved.trim_end_matches(['\\', '/']).to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn cache_directory_precedence() {
        let root = cache_dir_from(|key| match key {
            "LOCALAPPDATA" => Some(PathBuf::from("Local")),
            "XDG_CACHE_HOME" => Some(PathBuf::from("/cache")),
            "HOME" => Some(PathBuf::from("/home/test")),
            _ => None,
        });
        #[cfg(windows)]
        assert_eq!(root, Some(PathBuf::from("Local/wrapped/cache")));
        #[cfg(target_os = "macos")]
        assert_eq!(
            root,
            Some(PathBuf::from("/home/test/Library/Caches/wrapped"))
        );
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            assert_eq!(root, Some(PathBuf::from("/cache/wrapped")));
            let fallback = cache_dir_from(|key| match key {
                "XDG_CACHE_HOME" => Some(PathBuf::from("relative")),
                "HOME" => Some(PathBuf::from("/home/test")),
                _ => None,
            });
            assert_eq!(fallback, Some(PathBuf::from("/home/test/.cache/wrapped")));
        }
        assert_eq!(cache_dir_from(|_| None), None);
        let mut options = crate::common::CollectOptions {
            cache_dir: Some(PathBuf::from("override")),
            ..Default::default()
        };
        assert_eq!(options.effective_cache_dir(), options.cache_dir);
        options.no_cache = true;
        assert_eq!(options.effective_cache_dir(), None);
    }

    #[test]
    fn filetime_ticks_round_trip() {
        let temp = PrivateDir::new().unwrap();
        let file = create_private_file(&temp.path().join("ticks")).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_700))
            .unwrap();
        let meta = file.metadata().unwrap();
        let ticks = mtime_100ns(&meta);
        let elapsed = meta.modified().unwrap().duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(ticks, UNIX_EPOCH_TICKS + (elapsed.as_nanos() / 100) as u64);
        assert_eq!(mtime_unix_ms(ticks), Some(elapsed.as_millis() as i64));
        assert_eq!(mtime_unix_ms(0), None);
        #[cfg(windows)]
        assert_eq!(ticks, meta.last_write_time());
    }

    #[test]
    fn concurrent_offsets_and_short_reads() {
        let temp = PrivateDir::new().unwrap();
        let path = temp.path().join("ranges");
        fs::write(&path, b"0000111122223333").unwrap();
        let file = open_shared_seq(&path).unwrap();
        std::thread::scope(|scope| {
            for i in 0..4u8 {
                let f = &file;
                scope.spawn(move || {
                    for _ in 0..64 {
                        let mut buf = [0; 4];
                        assert!(read_exact_at_offset(f, &mut buf, u64::from(i) * 4));
                        assert_eq!(buf, [b'0' + i; 4]);
                    }
                });
            }
        });
        assert!(read_exact_at_offset(&file, &mut [], 16));
        assert!(!read_exact_at_offset(&file, &mut [0; 5], 12));
        #[cfg(unix)]
        {
            use std::io::Seek;
            assert_eq!((&file).stream_position().unwrap(), 0);
        }
        #[cfg(windows)]
        {
            let _writer = OpenOptions::new().write(true).open(&path).unwrap();
            fs::rename(&path, temp.path().join("renamed")).unwrap();
        }
    }

    #[test]
    fn concurrent_cache_writers_publish_whole_files() {
        let temp = PrivateDir::new().unwrap();
        let path = temp.path().join("cache/data.bin");
        std::thread::scope(|scope| {
            for i in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    write_cache(path, |f| f.write_all(&[i; 4096])).unwrap();
                    let data = read_shared_bytes(path).unwrap();
                    assert_eq!(data, vec![data[0]; 4096]);
                });
            }
        });
        let previous = read_shared_bytes(&path).unwrap();
        let failed = write_cache(&path, |f| {
            f.write_all(b"incomplete")?;
            Err(io::ErrorKind::Interrupted.into())
        });
        assert!(failed.is_err());
        assert_eq!(read_shared_bytes(&path).unwrap(), previous);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
            assert_eq!(
                fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
                0o700
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn skips_links_and_distinguishes_non_utf8_names() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;
        let temp = PrivateDir::new().unwrap();
        let file = temp.path().join("source");
        let link = temp.path().join("link");
        fs::write(&file, b"source").unwrap();
        symlink(&file, &link).unwrap();
        assert!(!is_file(&link));
        assert!(open_shared_seq(&link).is_err());
        assert!(create_private_file(&link).is_err());
        assert_eq!(read_shared_bytes(&file).unwrap(), b"source");
        let a = temp.path().join(OsStr::from_bytes(b"\xff"));
        let b = temp.path().join(OsStr::from_bytes(b"\xfe"));
        assert_ne!(path_key(&a), path_key(&b));
    }

    #[cfg(windows)]
    #[test]
    fn fixed_directory_accepts_windows_junction() {
        let temp = PrivateDir::new().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("data")).unwrap();
        fs::write(root.join("data/log.jsonl"), b"{}\n").unwrap();
        // A local junction works without Windows developer mode or symlink privileges.
        let result = std::process::Command::new("cmd.exe")
            .current_dir(root)
            .args(["/D", "/C", "mklink", "/J", "archived_sessions", "data"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let entry = root.join("archived_sessions");
        assert!(is_dir(&entry));
        assert_eq!(read_dir(&entry).unwrap().count(), 1);
        assert!(is_file(&entry.join("log.jsonl")));
        assert!(!is_dir(&entry.join("log.jsonl")));
    }

    #[cfg(unix)]
    #[test]
    fn fixed_directory_skips_unix_child_link() {
        let temp = PrivateDir::new().unwrap();
        let data = temp.path().join("data");
        let entry = temp.path().join("archived_sessions");
        fs::create_dir(&data).unwrap();
        std::os::unix::fs::symlink(&data, &entry).unwrap();
        assert!(!is_dir(&entry));
        assert!(read_dir(&entry).is_err());
    }
}
