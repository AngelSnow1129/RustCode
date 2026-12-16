//! Cross-platform atomic file write: tempfile in same dir -> fsync -> persist
//! -> parent dir fsync. POSIX durability + Windows MoveFileEx semantics.
//! Ported from `rustcode-core`'s `fs_atomic` for the `plugin` feature (trust store).
//!
//! A mode without group/other bits (e.g. `0o600`) is owner-only: Unix uses
//! `chmod`, Windows installs a DACL granting only the current process user.
//! ACL setup failures are propagated, never silently ignored.

use anyhow::{Context, Result};
use std::fs::File;
use std::io::Write;
use std::path::Path;

/// `true` when `mode` grants no group/other access and therefore needs an
/// owner-only ACL on platforms without Unix permissions.
#[cfg(not(unix))]
fn is_owner_only_mode(mode: u32) -> bool {
    mode & 0o077 == 0
}

/// Apply the requested Unix-style `mode` to the just-written temp file.
///
/// Shared by `fs::atomic_write` and `setup::fs_atomic::atomic_write` so the
/// Windows owner-only DACL is implemented in exactly one place.
pub(crate) fn apply_file_mode(file: &File, path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("atomic_write: chmod({:o}, {})", mode, path.display()))
    }
    #[cfg(windows)]
    {
        if is_owner_only_mode(mode) {
            restrict_to_owner_windows(file, path)?;
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        if is_owner_only_mode(mode) {
            anyhow::bail!(
                "atomic_write: owner-only mode {:#o} for {} is unsupported on this target",
                mode,
                path.display()
            );
        }
        Ok(())
    }
}

/// Install a DACL with a single `GENERIC_ALL` ACE for the current process user.
///
/// Equivalent to Unix `0600`: the owner keeps full control, every other
/// principal is denied by omission. Uses only APIs from the already-enabled
/// `Win32_Security`, `Win32_Foundation` and `Win32_System_Threading` features
/// of `windows-sys` -- no new dependency and no Cargo.toml change.
#[cfg(windows)]
fn restrict_to_owner_windows(file: &File, path: &Path) -> Result<()> {
    use std::ffi::c_void;
    use std::io::Error as IoError;
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
    use windows_sys::Win32::Security::{
        AddAccessAllowedAce, GetLengthSid, GetTokenInformation, InitializeAcl,
        InitializeSecurityDescriptor, SetKernelObjectSecurity, SetSecurityDescriptorDacl,
        ACCESS_ALLOWED_ACE, ACL, DACL_SECURITY_INFORMATION, PSID, SECURITY_DESCRIPTOR, TOKEN_QUERY,
        TOKEN_USER, TokenUser, ACL_REVISION,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let last_error = |op: &str| -> anyhow::Error {
        anyhow::Error::new(IoError::last_os_error()).context(format!(
            "atomic_write: Windows ACL {} failed for {}",
            op,
            path.display()
        ))
    };

    // HANDLE is *mut c_void on windows-sys 0.61; initialize with null_mut(),
    // not integer 0 (E0308 on every Windows target).
    let mut token: HANDLE = std::ptr::null_mut();
    // GetCurrentProcess() is a pseudo-handle: it must NOT be closed.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(last_error("OpenProcessToken"));
    }

    let outcome = (|| -> Result<()> {
        // TOKEN_USER carries the caller's SID; the first call sizes the buffer.
        let mut needed: u32 = 0;
        unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed) };
        if needed == 0 {
            return Err(last_error("GetTokenInformation(size)"));
        }
        // usize words keep the buffer pointer-aligned for TOKEN_USER.
        let mut user_buf =
            vec![0usize; (needed as usize + size_of::<usize>() - 1) / size_of::<usize>()];
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                user_buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(last_error("GetTokenInformation(TokenUser)"));
        }
        let user = unsafe { &*user_buf.as_ptr().cast::<TOKEN_USER>() };
        let sid: PSID = user.User.Sid;

        // One allow ACE for the owner. ACCESS_ALLOWED_ACE embeds the SID after
        // its fixed part; ACL header + ACE must stay DWORD-aligned.
        let sid_len = unsafe { GetLengthSid(sid) } as usize;
        let ace_len = (size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>() + sid_len + 3) & !3;
        let align = size_of::<usize>();
        let acl_offset = (size_of::<SECURITY_DESCRIPTOR>() + align - 1) / align * align;
        let acl_len = size_of::<ACL>() + ace_len;
        let total = acl_offset + acl_len;
        // usize words keep both the SD header and the embedded ACL aligned.
        let mut sd_buf = vec![0usize; (total + align - 1) / align];
        let base = sd_buf.as_mut_ptr();
        let sd = base.cast::<c_void>();
        let acl = unsafe { base.add(acl_offset / align) }.cast::<ACL>();

        if unsafe { InitializeSecurityDescriptor(sd, 1) } == 0 {
            return Err(last_error("InitializeSecurityDescriptor"));
        }
        if unsafe { InitializeAcl(acl, acl_len as u32, ACL_REVISION) } == 0 {
            return Err(last_error("InitializeAcl"));
        }
        if unsafe { AddAccessAllowedAce(acl, ACL_REVISION, GENERIC_ALL, sid) } == 0 {
            return Err(last_error("AddAccessAllowedAce"));
        }
        // Self-relative SD: the ACL lives in the same buffer after the header.
        if unsafe { SetSecurityDescriptorDacl(sd, 1, acl, 0) } == 0 {
            return Err(last_error("SetSecurityDescriptorDacl"));
        }
        if unsafe {
            SetKernelObjectSecurity(
                file.as_raw_handle() as HANDLE,
                DACL_SECURITY_INFORMATION,
                sd,
            )
        } == 0
        {
            return Err(last_error("SetKernelObjectSecurity"));
        }
        Ok(())
    })();

    let close_error = if unsafe { CloseHandle(token) } == 0 {
        Some(IoError::last_os_error())
    } else {
        None
    };
    outcome?;
    if let Some(err) = close_error {
        return Err(
            anyhow::Error::new(err).context("atomic_write: Windows ACL CloseHandle(token) failed"),
        );
    }
    Ok(())
}

/// Atomically write `content` to `path`. Uses a temp file in the **same parent
/// directory** (avoids EXDEV on iCloud/Dropbox symlinks), fsyncs the file
/// before persist, then fsyncs the parent directory for POSIX durability.
///
/// `mode` is the Unix file mode (`0o644` normal, `0o600` secrets); a mode with
/// no group/other bits is enforced as owner-only on Windows as well.
pub fn atomic_write(path: &Path, content: &[u8], mode: u32) -> Result<()> {
    let parent = path.parent().context("atomic_write: path has no parent")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("atomic_write: create_dir_all({})", parent.display()))?;

    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("atomic_write: NamedTempFile::new_in({})", parent.display()))?;
    tmp.write_all(content)
        .with_context(|| format!("atomic_write: write({})", tmp.path().display()))?;
    tmp.as_file_mut()
        .sync_all()
        .with_context(|| format!("atomic_write: fsync({})", tmp.path().display()))?;

    // Owner-only modes become a Windows DACL too; failures are propagated.
    apply_file_mode(tmp.as_file(), path, mode)?;

    tmp.persist(path)
        .map_err(|e| anyhow::anyhow!("atomic_write: persist({}): {}", path.display(), e.error))?;

    #[cfg(not(windows))]
    let dir = File::open(parent)
        .with_context(|| format!("atomic_write: open parent dir {}", parent.display()))?;
    #[cfg(windows)]
    let dir = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(0x02000000) // FILE_FLAG_BACKUP_SEMANTICS
            .open(parent)
            .with_context(|| format!("atomic_write: open parent dir {}", parent.display()))?
    };
    #[cfg(unix)]
    dir.sync_all()
        .with_context(|| format!("atomic_write: fsync parent {}", parent.display()))?;
    #[cfg(windows)]
    let _ = dir;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_creates_file_with_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hello.txt");
        atomic_write(&path, b"hello world", 0o644).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");
    }

    #[test]
    fn atomic_write_overwrites_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, b"original").unwrap();
        atomic_write(&path, b"updated", 0o644).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"updated");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_sets_mode_0600_for_secrets() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.json");
        atomic_write(&path, b"{}", 0o600).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn atomic_write_creates_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/c/file.txt");
        atomic_write(&path, b"deep", 0o644).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"deep");
    }

    #[test]
    fn atomic_write_overwrite_shorter_leaves_no_trailing_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trailing.txt");
        atomic_write(&path, &vec![b'A'; 1000], 0o644).unwrap();
        atomic_write(&path, b"BBBBBBBBBB", 0o644).unwrap();
        let read = std::fs::read(&path).unwrap();
        assert_eq!(read, b"BBBBBBBBBB");
        assert!(!read.contains(&b'A'));
    }
}
