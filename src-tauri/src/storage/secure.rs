//! Owner-only files for the local datastore.
//!
//! Directory and file modes are forced after creation so a permissive umask
//! cannot leave assessment data readable by other local accounts. Existing
//! symlinks are rejected instead of followed.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

const DIR_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;

static UMASK_LOCK: Mutex<()> = Mutex::new(());
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn with_private_umask<T>(f: impl FnOnce() -> T) -> T {
    let _guard = UMASK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    #[cfg(unix)]
    let previous = unsafe { libc::umask(0o077) };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    #[cfg(unix)]
    unsafe {
        libc::umask(previous);
    }
    match result {
        Ok(value) => value,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

#[cfg(unix)]
fn owned(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.uid() == unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn owned(_meta: &fs::Metadata) -> bool {
    true
}

pub fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

pub fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}

fn restrict(path: &Path, is_dir: bool) -> Result<(), String> {
    #[cfg(unix)]
    {
        let mode = if is_dir { DIR_MODE } else { FILE_MODE };
        let mut perms = fs::symlink_metadata(path)
            .map_err(|err| format!("failed to inspect {}: {err}", path.display()))?
            .permissions();
        perms.set_mode(mode);
        fs::set_permissions(path, perms)
            .map_err(|err| format!("failed to set permissions on {}: {err}", path.display()))
    }
    #[cfg(windows)]
    {
        let user = std::env::var("USERNAME")
            .map_err(|_| "USERNAME is unset; cannot restrict the datastore".to_string())?;
        let grant = if is_dir {
            format!("{user}:(OI)(CI)F")
        } else {
            format!("{user}:F")
        };
        let mut icacls = std::process::Command::new("icacls");
        icacls
            .arg(path)
            .args(["/inheritance:r", "/grant:r"])
            .arg(grant)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            icacls.creation_flags(0x0800_0000);
        }
        let status = icacls.status()
            .map_err(|err| format!("failed to run icacls on {}: {err}", path.display()))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "failed to restrict permissions on {}",
                path.display()
            ))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, is_dir);
        Ok(())
    }
}

fn inspect(path: &Path, expect_dir: bool) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|err| format!("failed to inspect {}: {err}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing symlink at {}", path.display()));
    }
    if expect_dir && !meta.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    if !expect_dir && !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if !owned(&meta) {
        return Err(format!(
            "refusing {} not owned by the current user",
            path.display()
        ));
    }
    Ok(())
}

/// Create `path` as an owner-only directory, or tighten it when it already exists.
///
/// Missing ancestors are created owner-only. An existing parent such as the
/// home directory or `/tmp` is left unchanged. A symlink at `path` is refused.
pub fn ensure_private_dir_sync(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("empty directory path".to_string());
    }
    if fs::symlink_metadata(path).is_ok() {
        inspect(path, true)?;
        restrict(path, true)?;
        return Ok(());
    }

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && parent != path {
            match fs::symlink_metadata(parent) {
                Err(_) => ensure_private_dir_sync(parent)?,
                Ok(_) => {
                    let followed = fs::metadata(parent)
                        .map_err(|err| format!("failed to inspect {}: {err}", parent.display()))?;
                    if !followed.is_dir() {
                        return Err(format!("parent is not a directory: {}", parent.display()));
                    }
                }
            }
        }
    }

    let created = with_private_umask(|| fs::create_dir(path));
    match created {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(format!("failed to create {}: {err}", path.display()));
        }
    }
    inspect(path, true)?;
    restrict(path, true)?;
    Ok(())
}

fn temp_file_path(parent: &Path, file_name: &std::ffi::OsStr) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let safe_name = file_name.to_string_lossy().replace(['/', '\\'], "_");
    parent.join(format!(".{safe_name}.{}.{seq}.tmp", std::process::id()))
}

/// Atomically replace `path` with owner-read/write contents, independent of umask.
///
/// The parent directory mode is not changed. The destination must not be a symlink.
pub fn write_private_sync(path: &Path, contents: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("path has no parent: {}", path.display()))?;
    let parent_meta = fs::metadata(parent)
        .map_err(|err| format!("failed to inspect {}: {err}", parent.display()))?;
    if !parent_meta.is_dir() {
        return Err(format!("parent is not a directory: {}", parent.display()));
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("path has no file name: {}", path.display()))?;

    if fs::symlink_metadata(path).is_ok() {
        inspect(path, false)?;
    }

    let tmp = temp_file_path(parent, file_name);
    let write_result = (|| -> Result<(), String> {
        let mut file = with_private_umask(|| -> io::Result<File> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(FILE_MODE);
            options.open(&tmp)
        })
        .map_err(|err| format!("failed to create temporary file: {err}"))?;

        file.write_all(contents)
            .map_err(|err| format!("failed to write temporary file: {err}"))?;
        file.sync_all()
            .map_err(|err| format!("failed to sync temporary file: {err}"))?;
        #[cfg(unix)]
        {
            file.set_permissions(fs::Permissions::from_mode(FILE_MODE))
                .map_err(|err| format!("failed to set temporary file mode: {err}"))?;
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    if let Err(err) = restrict(&tmp, false) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    #[cfg(windows)]
    if fs::symlink_metadata(path).is_ok() {
        if let Err(err) = fs::remove_file(path) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("failed to replace {}: {err}", path.display()));
        }
    }

    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to replace {}: {err}", path.display()));
    }
    restrict(path, false)?;
    Ok(())
}

pub fn read_private_sync(path: &Path) -> Result<String, String> {
    inspect(path, false)?;
    #[cfg(unix)]
    {
        let mut options = OpenOptions::new();
        options.read(true).custom_flags(libc::O_NOFOLLOW);
        let mut file = options.open(path).map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                format!("refusing symlink at {}", path.display())
            } else {
                format!("failed to read {}: {err}", path.display())
            }
        })?;
        let mut buf = String::new();
        file.read_to_string(&mut buf)
            .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
        return Ok(buf);
    }
    #[cfg(not(unix))]
    {
        fs::read_to_string(path).map_err(|err| format!("failed to read {}: {err}", path.display()))
    }
}

pub fn tighten_file_sync(path: &Path) -> Result<(), String> {
    inspect(path, false)?;
    restrict(path, false)
}

/// Walk an existing datastore and force owner-only modes.
/// Symlinks are left in place and are not followed.
pub fn harden_tree_sync(root: &Path) -> Result<(), String> {
    ensure_private_dir_sync(root)?;
    harden_children(root)?;
    Ok(())
}

fn harden_children(dir: &Path) -> Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => return Err(format!("failed to read {}: {err}", dir.display())),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() || !owned(&meta) {
            continue;
        }
        if meta.is_dir() {
            let _ = restrict(&path, true);
            let _ = harden_children(&path);
        } else if meta.is_file() {
            let _ = restrict(&path, false);
        }
    }
    Ok(())
}

pub async fn ensure_private_dir(path: &Path) -> Result<(), String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || ensure_private_dir_sync(&path))
        .await
        .map_err(|err| format!("storage task failed: {err}"))?
}

pub async fn write_private(path: &Path, contents: &str) -> Result<(), String> {
    let path = path.to_path_buf();
    let contents = contents.to_owned();
    tokio::task::spawn_blocking(move || write_private_sync(&path, contents.as_bytes()))
        .await
        .map_err(|err| format!("storage task failed: {err}"))?
}

pub async fn read_private(path: &Path) -> Result<String, String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || read_private_sync(&path))
        .await
        .map_err(|err| format!("storage task failed: {err}"))?
}

pub async fn tighten_file(path: &Path) -> Result<(), String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || tighten_file_sync(&path))
        .await
        .map_err(|err| format!("storage task failed: {err}"))?
}

pub async fn harden_tree(path: &Path) -> Result<(), String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || harden_tree_sync(&path))
        .await
        .map_err(|err| format!("storage task failed: {err}"))?
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    struct UmaskGuard(libc::mode_t);
    impl Drop for UmaskGuard {
        fn drop(&mut self) {
            unsafe { libc::umask(self.0) };
        }
    }

    #[test]
    fn private_modes_ignore_umask_and_reject_symlinks() {
        let previous = unsafe { libc::umask(0o022) };
        let _guard = UmaskGuard(previous);

        let root = std::env::temp_dir().join(format!(
            "fulgul-secure-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("loot")).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(root.join("loot"), fs::Permissions::from_mode(0o755)).unwrap();
        let legacy = root.join("loot").join("record.json");
        fs::write(&legacy, b"{\"value\":\"legacy\"}").unwrap();
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o644)).unwrap();

        harden_tree_sync(&root).unwrap();
        assert_eq!(mode_of(&root), 0o700, "datastore root must be owner-only");
        assert_eq!(mode_of(&root.join("loot")), 0o700);
        assert_eq!(mode_of(&legacy), 0o600);

        let parent = root.join("unchanged-parent");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        let file = parent.join("secret.json");
        write_private_sync(&file, b"canary-secret").unwrap();
        assert_eq!(
            mode_of(&parent),
            0o755,
            "file writes must not chmod the parent"
        );
        assert_eq!(mode_of(&file), 0o600);
        assert_eq!(read_private_sync(&file).unwrap(), "canary-secret");

        let link = parent.join("link.json");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let link_read = read_private_sync(&link).unwrap_err();
        assert!(link_read.contains("symlink"), "{link_read}");
        let link_write = write_private_sync(&link, b"nope").unwrap_err();
        assert!(link_write.contains("symlink"), "{link_write}");

        let dir_link = root.join("linked-dir");
        std::os::unix::fs::symlink(&parent, &dir_link).unwrap();
        let dir_err = ensure_private_dir_sync(&dir_link).unwrap_err();
        assert!(dir_err.contains("symlink"), "{dir_err}");

        let _ = fs::remove_dir_all(&root);
    }
}
