//! Filesystem primitives whose atomicity is part of the safety contract.

use std::path::{Component, Path, PathBuf};

#[cfg(any(target_os = "linux", target_os = "android"))]
use crate::failpoints;
use crate::{Error, Result};

pub fn bounded_sibling_path(path: &Path, name: impl AsRef<std::ffi::OsStr>) -> PathBuf {
    let name = name.as_ref();
    if name.as_encoded_bytes().len() <= 255 {
        return path.with_file_name(name);
    }
    // Retain the operation and role identity without exceeding common filesystem limits.
    let digest = blake3::hash(name.as_encoded_bytes());
    path.with_file_name(format!(".rsbts-{digest}.tmp"))
}

pub fn validate_absolute_root_path(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        return Err(Error::Root(format!(
            "root path must be absolute: {}",
            path.display()
        )));
    }
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(Error::Root(format!(
            "root path contains a parent component: {}",
            path.display()
        )));
    }
    Ok(())
}

/// A directory-handle-backed mutation boundary.
///
/// On Linux, every component is resolved by the kernel beneath the already
/// opened root while symlinks and magic links are forbidden. Keeping this
/// abstraction at the write boundary prevents a path validation/check-use
/// race from redirecting a mutation outside the library.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[derive(Debug)]
pub struct AnchoredRoot {
    path: PathBuf,
    fd: rustix::fd::OwnedFd,
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[derive(Debug)]
pub struct AnchoredRoot;

/// A component-checking root for read-only inspection on every supported platform.
///
/// Linux reuses the kernel-anchored backend. Other platforms validate every
/// root-relative component immediately before opening the leaf. This fallback
/// never authorizes mutation; mutation workflows still require the anchored
/// backend and revalidate entry identity at their execution boundaries.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[derive(Debug)]
pub struct ReadRoot {
    anchored: AnchoredRoot,
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[derive(Debug)]
pub struct ReadRoot {
    path: PathBuf,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl ReadRoot {
    pub fn open(path: &Path) -> Result<Self> {
        AnchoredRoot::open(path).map(|anchored| Self { anchored })
    }

    pub fn open_file(&self, path: &Path) -> Result<std::fs::File> {
        self.anchored.open_file(path)
    }

    pub fn entry_metadata(&self, path: &Path) -> Result<std::fs::Metadata> {
        self.anchored.entry_metadata(path)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl ReadRoot {
    pub fn open(path: &Path) -> Result<Self> {
        validate_absolute_root_path(path)?;
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(Error::Root(format!(
                "read root is not a real directory: {}",
                path.display()
            )));
        }
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    pub fn open_file(&self, path: &Path) -> Result<std::fs::File> {
        let metadata = self.validate_entry(path)?;
        if !metadata.is_file() {
            return Err(Error::Root(format!(
                "read target is not a regular file: {}",
                path.display()
            )));
        }
        Ok(std::fs::File::open(path)?)
    }

    pub fn entry_metadata(&self, path: &Path) -> Result<std::fs::Metadata> {
        self.validate_entry(path)
    }

    fn validate_entry(&self, path: &Path) -> Result<std::fs::Metadata> {
        let relative = path.strip_prefix(&self.path).map_err(|_error| {
            Error::Root(format!(
                "path escapes read root {}: {}",
                self.path.display(),
                path.display()
            ))
        })?;
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(Error::Root(format!(
                "path is not a safe root-relative file: {}",
                path.display()
            )));
        }
        let mut current = self.path.clone();
        let mut components = relative.components().peekable();
        let mut final_metadata = None;
        while let Some(Component::Normal(component)) = components.next() {
            current.push(component);
            let metadata = std::fs::symlink_metadata(&current)?;
            if metadata.file_type().is_symlink() {
                return Err(Error::Root(format!(
                    "read path contains a symlink: {}",
                    current.display()
                )));
            }
            if components.peek().is_some() && !metadata.is_dir() {
                return Err(Error::Root(format!(
                    "read path parent is not a directory: {}",
                    current.display()
                )));
            }
            final_metadata = Some(metadata);
        }
        final_metadata.ok_or_else(|| {
            Error::Root(format!(
                "read path has no file component: {}",
                path.display()
            ))
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[expect(
    clippy::unused_self,
    reason = "The unsupported platform must use the Linux method signatures."
)]
impl AnchoredRoot {
    pub fn open(_path: &Path) -> Result<Self> {
        Err(Error::Root(
            "this platform has no implemented symlink-safe anchored mutation backend".into(),
        ))
    }

    pub fn open_or_create(_path: &Path) -> Result<Self> {
        Err(Error::Root(
            "this platform has no implemented symlink-safe anchored mutation backend".into(),
        ))
    }

    pub fn create_parent_all(&self, _path: &Path) -> Result<()> {
        unreachable!("an unsupported anchored root cannot be constructed")
    }

    pub fn copy_new_observed<F>(
        &self,
        _source: &Path,
        _destination: &Path,
        _observed: F,
    ) -> Result<()>
    where
        F: FnOnce(&std::fs::Metadata) -> Result<()>,
    {
        unreachable!("an unsupported anchored root cannot be constructed")
    }

    pub fn write_new_observed<F>(
        &self,
        _destination: &Path,
        _bytes: &[u8],
        _observed: F,
    ) -> Result<()>
    where
        F: FnOnce(&std::fs::Metadata) -> Result<()>,
    {
        unreachable!("an unsupported anchored root cannot be constructed")
    }

    pub fn write_new_stream_observed<F, W>(
        &self,
        _destination: &Path,
        _observed: F,
        _write: W,
    ) -> Result<()>
    where
        F: FnOnce(&std::fs::Metadata) -> Result<()>,
        W: FnOnce(&mut std::fs::File) -> Result<()>,
    {
        unreachable!("an unsupported anchored root cannot be constructed")
    }

    pub fn symlink_new_observed<F>(
        &self,
        _source: &Path,
        _destination: &Path,
        _observed: F,
    ) -> Result<()>
    where
        F: FnOnce(&std::fs::Metadata) -> Result<()>,
    {
        unreachable!("an unsupported anchored root cannot be constructed")
    }

    pub fn rename_noreplace(&self, _source: &Path, _destination: &Path) -> Result<()> {
        unreachable!("an unsupported anchored root cannot be constructed")
    }

    pub fn remove_file(&self, _path: &Path) -> Result<()> {
        unreachable!("an unsupported anchored root cannot be constructed")
    }

    pub fn open_file(&self, _path: &Path) -> Result<std::fs::File> {
        unreachable!("an unsupported anchored root cannot be constructed")
    }

    pub fn open_file_read_write(&self, _path: &Path) -> Result<std::fs::File> {
        unreachable!("an unsupported anchored root cannot be constructed")
    }

    pub fn entry_metadata(&self, _path: &Path) -> Result<std::fs::Metadata> {
        unreachable!("an unsupported anchored root cannot be constructed")
    }

    pub fn read_link(&self, _path: &Path) -> Result<PathBuf> {
        unreachable!("an unsupported anchored root cannot be constructed")
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl AnchoredRoot {
    /// Open a real directory as the immutable anchor for later relative I/O.
    pub fn open(path: &Path) -> Result<Self> {
        validate_absolute_root_path(path)?;
        let mut fd = rustix::fs::open(
            "/",
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::empty(),
        )
        .map_err(io_error)?;
        for component in path.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            fd = open_directory(&fd, Path::new(name))?;
        }
        Ok(Self {
            path: path.to_path_buf(),
            fd,
        })
    }

    /// Create a missing absolute directory path one component at a time from
    /// the filesystem root, then retain the final directory handle as anchor.
    pub fn open_or_create(path: &Path) -> Result<Self> {
        validate_absolute_root_path(path)?;
        if path == Path::new("/") {
            return Self::open(path);
        }
        let mut current = rustix::fs::open(
            "/",
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::empty(),
        )
        .map_err(io_error)?;
        for component in path.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            match open_directory(&current, Path::new(name)) {
                Ok(next) => current = next,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match rustix::fs::mkdirat(
                        &current,
                        Path::new(name),
                        rustix::fs::Mode::RUSR
                            | rustix::fs::Mode::WUSR
                            | rustix::fs::Mode::XUSR
                            | rustix::fs::Mode::RGRP
                            | rustix::fs::Mode::XGRP
                            | rustix::fs::Mode::ROTH
                            | rustix::fs::Mode::XOTH,
                    ) {
                        Ok(()) => {}
                        Err(code) if code == rustix::io::Errno::EXIST => {}
                        Err(code) => return Err(io_error(code).into()),
                    }
                    failpoints::hit("fs.mkdir-root-component")?;
                    let next = open_directory(&current, Path::new(name))?;
                    rustix::fs::fsync(&current).map_err(io_error)?;
                    failpoints::hit("fs.sync-root-parent")?;
                    current = next;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            fd: current,
        })
    }

    /// Convert an absolute path to a validated non-empty path below this root.
    pub fn relative(&self, path: &Path) -> Result<PathBuf> {
        let relative = path.strip_prefix(&self.path).map_err(|_error| {
            Error::Root(format!(
                "path escapes anchored root {}: {}",
                self.path.display(),
                path.display()
            ))
        })?;
        validate_relative(relative)?;
        Ok(relative.to_path_buf())
    }

    /// Create missing parent directories without ever following a symlink.
    pub fn create_parent_all(&self, path: &Path) -> Result<()> {
        let relative = self.relative(path)?;
        let parent = relative.parent().ok_or_else(|| {
            Error::Root(format!("anchored path has no parent: {}", path.display()))
        })?;
        let mut current = rustix::io::dup(&self.fd).map_err(io_error)?;
        for component in parent.components() {
            let Component::Normal(name) = component else {
                return Err(Error::Root(format!(
                    "invalid anchored path component: {}",
                    path.display()
                )));
            };
            match open_directory(&current, Path::new(name)) {
                Ok(next) => current = next,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match rustix::fs::mkdirat(
                        &current,
                        Path::new(name),
                        rustix::fs::Mode::RUSR
                            | rustix::fs::Mode::WUSR
                            | rustix::fs::Mode::XUSR
                            | rustix::fs::Mode::RGRP
                            | rustix::fs::Mode::XGRP
                            | rustix::fs::Mode::ROTH
                            | rustix::fs::Mode::XOTH,
                    ) {
                        Ok(()) => {}
                        Err(code) if code == rustix::io::Errno::EXIST => {}
                        Err(code) => return Err(io_error(code).into()),
                    }
                    failpoints::hit("fs.mkdir-destination-parent")?;
                    let next = open_directory(&current, Path::new(name))?;
                    rustix::fs::fsync(&current).map_err(io_error)?;
                    failpoints::hit("fs.sync-destination-parent")?;
                    current = next;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Create and durably populate a new regular file below the root.
    /// Create a file, persist its acquired identity through `observed`, then
    /// expose the post-create failpoint and copy bytes.
    pub fn copy_new_observed<F>(&self, source: &Path, destination: &Path, observed: F) -> Result<()>
    where
        F: FnOnce(&std::fs::Metadata) -> Result<()>,
    {
        let mut input = std::fs::File::open(source)?;
        let mut output = self.create_new_file(destination)?;
        observed(&output.metadata()?)?;
        failpoints::hit("fs.create-new-file")?;
        failpoints::hit("fs.before-copy-staged-bytes")?;
        std::io::copy(&mut input, &mut output)?;
        failpoints::hit("fs.copy-staged-bytes")?;
        preserve_access(&input, &output)?;
        output.sync_all()?;
        failpoints::hit("fs.sync-staged-file")?;
        self.sync_parent(destination)
    }

    /// Create and durably populate a new regular file below the root.
    #[cfg(test)]
    pub fn write_new(&self, destination: &Path, bytes: &[u8]) -> Result<()> {
        self.write_new_observed(destination, bytes, |_metadata| Ok(()))
    }

    /// Create a file, persist its acquired identity through `observed`, then
    /// expose the post-create failpoint and write bytes.
    pub fn write_new_observed<F>(&self, destination: &Path, bytes: &[u8], observed: F) -> Result<()>
    where
        F: FnOnce(&std::fs::Metadata) -> Result<()>,
    {
        use std::io::Write as _;
        let mut output = self.create_new_file(destination)?;
        observed(&output.metadata()?)?;
        failpoints::hit("fs.create-new-file")?;
        failpoints::hit("fs.before-write-staged-bytes")?;
        output.write_all(bytes)?;
        failpoints::hit("fs.write-staged-bytes")?;
        output.sync_all()?;
        failpoints::hit("fs.sync-staged-file")?;
        self.sync_parent(destination)
    }

    /// Create and durably populate a file using a bounded streaming writer.
    pub fn write_new_stream_observed<F, W>(
        &self,
        destination: &Path,
        observed: F,
        write: W,
    ) -> Result<()>
    where
        F: FnOnce(&std::fs::Metadata) -> Result<()>,
        W: FnOnce(&mut std::fs::File) -> Result<()>,
    {
        let mut output = self.create_new_file(destination)?;
        observed(&output.metadata()?)?;
        failpoints::hit("fs.create-new-file")?;
        failpoints::hit("fs.before-write-staged-stream")?;
        write(&mut output)?;
        failpoints::hit("fs.write-staged-stream")?;
        output.sync_all()?;
        failpoints::hit("fs.sync-staged-file")?;
        self.sync_parent(destination)
    }

    /// Create a new symlink below the root without following its parent path.
    pub fn symlink_new_observed<F>(
        &self,
        source: &Path,
        destination: &Path,
        observed: F,
    ) -> Result<()>
    where
        F: FnOnce(&std::fs::Metadata) -> Result<()>,
    {
        let (parent, name) = self.open_parent(destination)?;
        rustix::fs::symlinkat(source, &parent, name).map_err(io_error)?;
        observed(&self.entry_metadata(destination)?)?;
        failpoints::hit("fs.create-staged-symlink")?;
        rustix::fs::fsync(&parent).map_err(io_error)?;
        failpoints::hit("fs.sync-staged-symlink-parent")?;
        Ok(())
    }

    /// Atomically publish a staged entry without replacing any destination.
    pub fn rename_noreplace(&self, source: &Path, destination: &Path) -> Result<()> {
        let (source_parent, source_name) = self.open_parent(source)?;
        let (destination_parent, destination_name) = self.open_parent(destination)?;
        rustix::fs::renameat_with(
            &source_parent,
            source_name,
            &destination_parent,
            destination_name,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(io_error)?;
        failpoints::hit("fs.rename-noreplace")?;
        rustix::fs::fsync(&source_parent).map_err(io_error)?;
        failpoints::hit("fs.sync-rename-source-parent")?;
        rustix::fs::fsync(&destination_parent).map_err(io_error)?;
        failpoints::hit("fs.sync-rename-destination-parent")?;
        Ok(())
    }

    /// Remove a leaf and durably record the directory change.
    pub fn remove_file(&self, path: &Path) -> Result<()> {
        let (parent, name) = self.open_parent(path)?;
        rustix::fs::unlinkat(&parent, name, rustix::fs::AtFlags::empty()).map_err(io_error)?;
        failpoints::hit("fs.unlink")?;
        rustix::fs::fsync(&parent).map_err(io_error)?;
        failpoints::hit("fs.sync-unlink-parent")?;
        Ok(())
    }

    /// Open a regular file below the anchor without following any symlink.
    pub fn open_file(&self, path: &Path) -> Result<std::fs::File> {
        let relative = self.relative(path)?;
        let fd = rustix::fs::openat2(
            &self.fd,
            &relative,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::empty(),
            safe_resolve_flags(),
        )
        .map_err(io_error)?;
        Ok(fd.into())
    }

    /// Open an existing regular file for a staged rewrite without following symlinks.
    pub fn open_file_read_write(&self, path: &Path) -> Result<std::fs::File> {
        let relative = self.relative(path)?;
        let fd = rustix::fs::openat2(
            &self.fd,
            &relative,
            rustix::fs::OFlags::RDWR | rustix::fs::OFlags::CLOEXEC | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::empty(),
            safe_resolve_flags(),
        )
        .map_err(io_error)?;
        Ok(fd.into())
    }

    /// Read an entry's own metadata without following a final symlink.
    pub fn entry_metadata(&self, path: &Path) -> Result<std::fs::Metadata> {
        let relative = self.relative(path)?;
        let fd = rustix::fs::openat2(
            &self.fd,
            &relative,
            rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::empty(),
            safe_resolve_flags(),
        )
        .map_err(io_error)?;
        let entry: std::fs::File = fd.into();
        Ok(entry.metadata()?)
    }

    /// Read a symlink payload relative to its already-opened parent.
    pub fn read_link(&self, path: &Path) -> Result<PathBuf> {
        use std::os::unix::ffi::OsStringExt as _;
        let (parent, name) = self.open_parent(path)?;
        let target = rustix::fs::readlinkat(&parent, name, Vec::new()).map_err(io_error)?;
        Ok(PathBuf::from(std::ffi::OsString::from_vec(
            target.as_bytes().to_vec(),
        )))
    }

    fn create_new_file(&self, destination: &Path) -> Result<std::fs::File> {
        let (parent, name) = self.open_parent(destination)?;
        failpoints::hit("fs.before-create-new-file")?;
        let fd = rustix::fs::openat2(
            &parent,
            name,
            rustix::fs::OFlags::WRONLY
                | rustix::fs::OFlags::CREATE
                | rustix::fs::OFlags::EXCL
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            safe_resolve_flags(),
        )
        .map_err(io_error)?;
        Ok(fd.into())
    }

    fn open_parent(&self, path: &Path) -> Result<(rustix::fd::OwnedFd, PathBuf)> {
        let relative = self.relative(path)?;
        let name = relative.file_name().ok_or_else(|| {
            Error::Root(format!("anchored path has no filename: {}", path.display()))
        })?;
        let parent = relative
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let fd = rustix::fs::openat2(
            &self.fd,
            parent,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::empty(),
            safe_resolve_flags(),
        )
        .map_err(io_error)?;
        Ok((fd, PathBuf::from(name)))
    }

    fn sync_parent(&self, path: &Path) -> Result<()> {
        let (parent, _) = self.open_parent(path)?;
        rustix::fs::fsync(&parent).map_err(io_error)?;
        failpoints::hit("fs.sync-parent")?;
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn open_directory(
    parent: &rustix::fd::OwnedFd,
    name: &Path,
) -> std::io::Result<rustix::fd::OwnedFd> {
    rustix::fs::openat2(
        parent,
        name,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::DIRECTORY
            | rustix::fs::OFlags::CLOEXEC
            | rustix::fs::OFlags::NOFOLLOW,
        rustix::fs::Mode::empty(),
        safe_resolve_flags(),
    )
    .map_err(io_error)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const fn safe_resolve_flags() -> rustix::fs::ResolveFlags {
    rustix::fs::ResolveFlags::BENEATH
        .union(rustix::fs::ResolveFlags::NO_SYMLINKS)
        .union(rustix::fs::ResolveFlags::NO_MAGICLINKS)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn validate_relative(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(Error::Root(format!(
            "path is not a safe root-relative path: {}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn io_error(error: rustix::io::Errno) -> std::io::Error {
    std::io::Error::from_raw_os_error(error.raw_os_error())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_noreplace_preserves_an_existing_destination() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source");
        let destination = temporary.path().join("destination");
        std::fs::write(&source, b"source")?;
        std::fs::write(&destination, b"destination")?;

        let result = AnchoredRoot::open(temporary.path())
            .and_then(|root| root.rename_noreplace(&source, &destination));
        assert!(result.is_err());
        assert_eq!(std::fs::read(&source)?, b"source");
        assert_eq!(std::fs::read(&destination)?, b"destination");
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn rename_noreplace_moves_when_destination_is_absent() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let source = temporary.path().join("source");
        let destination = temporary.path().join("destination");
        std::fs::write(&source, b"source")?;

        let root = AnchoredRoot::open(temporary.path())?;
        root.rename_noreplace(&source, &destination)?;
        assert!(!source.exists());
        assert_eq!(std::fs::read(&destination)?, b"source");
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn anchored_creation_rejects_a_symlink_parent() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root_path = temporary.path().join("library");
        let outside = temporary.path().join("outside");
        std::fs::create_dir(&root_path)?;
        std::fs::create_dir(&outside)?;
        std::os::unix::fs::symlink(&outside, root_path.join("album"))?;
        let root = AnchoredRoot::open(&root_path)?;
        let escaped = root_path.join("album/track.flac");

        assert!(root.create_parent_all(&escaped).is_err());
        assert!(root.write_new(&escaped, b"owned").is_err());
        assert!(!outside.join("track.flac").exists());
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn anchored_open_rejects_parent_components_before_selecting_a_directory() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let wrong = temporary.path().join("a/b");
        let intended = temporary.path().join("b");
        std::fs::create_dir_all(&wrong)?;
        std::fs::create_dir(&intended)?;
        let requested = temporary.path().join("a/../b");
        let result = AnchoredRoot::open(&requested);
        if let Ok(root) = &result {
            root.write_new(&requested.join("probe"), b"owned bytes")?;
        }
        assert!(
            !wrong.join("probe").exists(),
            "a parent component redirected the anchor into another directory"
        );
        assert!(result.is_err(), "an anchor accepted a parent component");
        assert!(!intended.join("probe").exists());
        let root = AnchoredRoot::open(&intended)?;
        root.write_new(&intended.join("ordinary"), b"ordinary bytes")?;
        assert_eq!(std::fs::read(intended.join("ordinary"))?, b"ordinary bytes");
        AnchoredRoot::open(Path::new("/"))?;
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn anchored_creation_rejects_parent_components_before_creating_any_directory() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let requested = temporary.path().join("new/../target");
        let result = AnchoredRoot::open_or_create(&requested);
        assert!(
            !temporary.path().join("new").exists(),
            "an invalid root created a directory before parent-component validation"
        );
        assert!(!temporary.path().join("target").exists());
        assert!(result.is_err(), "root creation accepted a parent component");
        let ordinary = temporary.path().join("ordinary/nested");
        let root = AnchoredRoot::open_or_create(&ordinary)?;
        root.write_new(&ordinary.join("probe"), b"ordinary bytes")?;
        assert_eq!(std::fs::read(ordinary.join("probe"))?, b"ordinary bytes");
        AnchoredRoot::open_or_create(Path::new("/"))?;
        Ok(())
    }

    #[test]
    fn read_roots_reject_parent_components() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        std::fs::create_dir_all(temporary.path().join("a/b"))?;
        let intended = temporary.path().join("b");
        std::fs::create_dir(&intended)?;
        let requested = temporary.path().join("a").join("..").join("b");
        assert!(
            ReadRoot::open(&requested).is_err(),
            "a read root accepted a parent component"
        );
        std::fs::write(intended.join("probe"), b"ordinary bytes")?;
        let root = ReadRoot::open(&intended)?;
        assert_eq!(root.entry_metadata(&intended.join("probe"))?.len(), 14);
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn anchored_publication_survives_a_parent_swap_without_escape() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root_path = temporary.path().join("library");
        let outside = temporary.path().join("outside");
        std::fs::create_dir(&root_path)?;
        std::fs::create_dir(&outside)?;
        let root = AnchoredRoot::open(&root_path)?;
        let staged = root_path.join("album/.track.stage");
        let destination = root_path.join("album/track.flac");
        root.create_parent_all(&destination)?;
        root.write_new(&staged, b"owned")?;

        std::fs::rename(root_path.join("album"), root_path.join("held"))?;
        std::os::unix::fs::symlink(&outside, root_path.join("album"))?;

        assert!(root.rename_noreplace(&staged, &destination).is_err());
        assert_eq!(
            std::fs::read(root_path.join("held/.track.stage"))?,
            b"owned"
        );
        assert!(!outside.join("track.flac").exists());
        Ok(())
    }
}

#[cfg(unix)]
fn preserve_access(input: &std::fs::File, output: &std::fs::File) -> Result<()> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let source = input.metadata()?;
    if source.uid() != output.metadata()?.uid() {
        return Err(Error::Root("Cannot preserve the file owner.".into()));
    }
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    {
        use rustix::fs::{fgetxattr, flistxattr, fsetxattr, XattrFlags};
        use std::os::unix::ffi::OsStrExt as _;
        let mut names = vec![0; 65536];
        let size = match flistxattr(input, names.as_mut_slice()) {
            Ok(size) => size,
            Err(rustix::io::Errno::NOTSUP) => 0,
            Err(err) => return Err(io_error(err).into()),
        };
        for bytes in names[..size].split(|b| *b == 0).filter(|n| !n.is_empty()) {
            if !bytes.starts_with(b"user.") && !cfg!(target_os = "macos") {
                continue;
            }
            let name = std::ffi::OsStr::from_bytes(bytes);
            let mut value = vec![0; 65536];
            let size = fgetxattr(input, name, value.as_mut_slice()).map_err(io_error)?;
            fsetxattr(output, name, &value[..size], XattrFlags::empty()).map_err(io_error)?;
        }
    }
    output.set_permissions(std::fs::Permissions::from_mode(source.mode() & 0o600))?;
    Ok(())
}
