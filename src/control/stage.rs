use anyhow::{Context, Result, bail, ensure};
use kanata_parser::cfg::{Cfg, FileContentProvider, new_from_provider};
use std::collections::HashSet;
#[cfg(unix)]
use std::ffi::CString;
use std::fs::File;
use std::io::Read;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

/// The directory handle pins the staging root across renames.
pub struct Stage {
    root: PathBuf,
    #[cfg(unix)]
    directory: File,
}

impl Stage {
    pub fn open(path: &Path) -> Result<Self> {
        let root = path.canonicalize().context("resolve staged directory")?;
        #[cfg(unix)]
        let directory = open_below(File::open("/")?, root.strip_prefix("/")?, true)
            .context("open staged directory")?;
        #[cfg(windows)]
        ensure!(root.is_dir(), "staging root must be a directory");
        Ok(Self {
            root,
            #[cfg(unix)]
            directory,
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn inherited_parts(&self) -> (&Path, RawFd) {
        (&self.root, self.directory.as_raw_fd())
    }

    /// Adopt the service's already opened staged directory.
    ///
    /// # Safety
    /// The caller owns the inherited descriptor and must not reuse or close it.
    #[cfg(target_os = "macos")]
    pub unsafe fn from_inherited(root: PathBuf, fd: RawFd) -> Result<Self> {
        ensure!(fd >= 3 && root.is_absolute(), "invalid inherited stage");
        super::close_on_exec(fd)?;
        let directory = unsafe { File::from_raw_fd(fd) };
        ensure!(
            directory.metadata()?.is_dir(),
            "inherited stage must be a directory"
        );
        Ok(Self { root, directory })
    }

    pub(crate) fn relative<'a>(&self, path: &'a Path) -> Result<&'a Path> {
        if path.is_absolute() {
            path.strip_prefix(&self.root)
                .context("path outside staged directory")
        } else {
            Ok(path)
        }
    }

    pub fn load(&self, path: &Path) -> Result<Cfg> {
        let path = self.relative(path)?;
        let text = self.read(path)?;
        let parent = path.parent().context("missing config directory")?;
        let mut seen = HashSet::from([path.components().collect::<PathBuf>()]);
        let mut read_include = |include: &Path| {
            let include = if include.is_absolute() {
                self.relative(include).map(Path::to_owned)
            } else {
                Ok(parent.join(include))
            }
            .map_err(|error| error.to_string())?;
            let include = include.components().collect::<PathBuf>();
            if !seen.insert(include.clone()) {
                return Err("file was already included".into());
            }
            self.read(&include).map_err(|error| format!("{error:#}"))
        };
        new_from_provider(
            &text,
            path,
            &mut FileContentProvider::new(&mut read_include),
        )
        .map_err(|error| anyhow::anyhow!("{error:?}"))
    }

    fn read(&self, path: &Path) -> Result<String> {
        ensure!(!path.as_os_str().is_empty(), "empty staged path");
        #[cfg(unix)]
        let mut file = open_below(self.directory.try_clone()?, path, false)?;
        #[cfg(windows)]
        let mut file = self.open_file(path)?;
        ensure!(
            file.metadata()?.is_file(),
            "staged config must be a regular file"
        );
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        Ok(text)
    }
    #[cfg(windows)]
    fn open_file(&self, path: &Path) -> Result<File> {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

        // The controller and child are the same interactive user. Reject reparse
        // points and alternate streams within its staging directory.
        const REPARSE_POINT: u32 = 0x400;
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let mut target = self.root.clone();
        let mut components = path.components().peekable();
        while let Some(component) = components.next() {
            let Component::Normal(name) = component else {
                bail!("staged paths must use ordinary path components");
            };
            let name = name.to_str().context("staged path must be valid Unicode")?;
            ensure!(
                !name.contains(':') && !name.ends_with(['.', ' ']),
                "invalid staged path component"
            );
            target.push(name);
            if components.peek().is_some() {
                let metadata = target.symlink_metadata()?;
                ensure!(
                    metadata.is_dir() && metadata.file_attributes() & REPARSE_POINT == 0,
                    "staged parent must be an ordinary directory"
                );
            }
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(target)?;
        ensure!(
            file.metadata()?.file_attributes() & REPARSE_POINT == 0,
            "staged file is a reparse point"
        );
        Ok(file)
    }
}

#[cfg(unix)]
fn open_below(mut directory: File, path: &Path, directory_only: bool) -> Result<File> {
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            bail!("staged paths must use ordinary path components");
        };
        let name = CString::new(name.as_bytes())?;
        let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let flags = if directory_only || components.peek().is_some() {
            flags | libc::O_DIRECTORY
        } else {
            flags
        };
        // Open relative to the already-open parent. No lookup follows a symlink.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("open staged path");
        }
        directory = unsafe { File::from_raw_fd(fd) };
    }
    Ok(directory)
}
