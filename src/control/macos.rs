use anyhow::{Context, Result, ensure};
use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
use core_foundation::data::CFData;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::string::{CFString, CFStringRef};
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::mem::size_of_val;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecGuestAttributeAudit: CFStringRef;
    fn SecRequirementCreateWithString(
        text: CFStringRef,
        flags: u32,
        requirement: *mut CFTypeRef,
    ) -> i32;
    fn SecCodeCopyGuestWithAttributes(
        host: CFTypeRef,
        attributes: CFDictionaryRef,
        flags: u32,
        code: *mut CFTypeRef,
    ) -> i32;
    fn SecCodeCheckValidity(code: CFTypeRef, flags: u32, requirement: CFTypeRef) -> i32;
}

pub(super) struct SocketPath {
    path: PathBuf,
    _lock: File,
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Keep the socket pathname under root custody, including on restart.
pub(super) fn bind(path: &Path) -> Result<(UnixListener, SocketPath)> {
    ensure!(
        path.is_absolute(),
        "the control socket path must be absolute"
    );
    let parent = path
        .parent()
        .context("missing control socket parent")?
        .canonicalize()?;
    let name = path
        .file_name()
        .context("missing control socket filename")?;
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "control socket service requires root"
    );
    for directory in parent.ancestors() {
        let metadata = directory.metadata()?;
        ensure!(
            metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
            "control socket directories must be root-owned and writable only by root"
        );
    }

    let path = parent.join(name);
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.with_added_extension("lock"))
        .context("open control socket lock")?;
    ensure!(
        lock.metadata()?.is_file(),
        "control socket lock must be a regular file"
    );
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error()).context("lock the control socket path");
    }

    match std::fs::symlink_metadata(&path) {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_socket() && metadata.uid() == 0,
                "control socket path is in use"
            );
            match UnixStream::connect(&path) {
                Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(&path)?
                }
                _ => anyhow::bail!("control socket path is in use"),
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let listener = UnixListener::bind(&path)?;
    let guard = SocketPath { path, _lock: lock };
    std::fs::set_permissions(&guard.path, std::fs::Permissions::from_mode(0o666))?;
    Ok((listener, guard))
}

pub(super) struct Requirement(CFTypeRef);

impl Requirement {
    pub(super) fn new(text: &str) -> Result<Self> {
        let text = CFString::new(text);
        let mut requirement = null();
        let status = unsafe {
            SecRequirementCreateWithString(text.as_concrete_TypeRef(), 0, &mut requirement)
        };
        ensure!(
            status == 0 && !requirement.is_null(),
            "invalid client requirement (OSStatus {status})"
        );
        Ok(Self(requirement))
    }

    pub(super) fn authorizes(&self, stream: &UnixStream) -> bool {
        // Darwin audit_token_t consists of eight 32-bit words. Pass the
        // original bytes to Security.framework without interpreting a UID/PID.
        let mut token = [0u8; 32];
        let mut length = size_of_val(&token) as libc::socklen_t;
        let status = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERTOKEN,
                token.as_mut_ptr().cast(),
                &mut length,
            )
        };
        if status != 0 || length as usize != token.len() {
            return false;
        }

        let key = unsafe { CFString::wrap_under_get_rule(kSecGuestAttributeAudit) };
        let attributes = CFDictionary::from_CFType_pairs(&[(key, CFData::from_buffer(&token))]);
        let mut code = null();
        let status = unsafe {
            SecCodeCopyGuestWithAttributes(
                null_mut(),
                attributes.as_concrete_TypeRef(),
                0,
                &mut code,
            )
        };
        if status != 0 || code.is_null() {
            return false;
        }

        unsafe {
            let status = SecCodeCheckValidity(code, 0, self.0);
            CFRelease(code);
            status == 0
        }
    }
}

impl Drop for Requirement {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}
