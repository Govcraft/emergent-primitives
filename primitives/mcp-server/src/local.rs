//! The endpoint is a local operator-controlled capability. Never replace
//! ordinary files or bind in a directory accessible to other users.
use crate::config::invalid;
use std::{
    fs::{self, DirBuilder, File, OpenOptions, Permissions},
    io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tokio::net::{UnixListener, UnixStream};

pub fn private_parent(path: &Path) -> io::Result<&Path> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| invalid("provide a path inside a private directory"))?;
    if !dir.exists() {
        DirBuilder::new().mode(0o700).recursive(true).create(dir)?;
    }
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(invalid("use a dedicated, owned directory with mode 0700"));
    }
    Ok(dir)
}

pub fn lock(path: &Path) -> io::Result<File> {
    private_parent(path)?;
    let mut lease = path.as_os_str().to_owned();
    lease.push(".lock");
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lease)?;
    lock.try_lock().map_err(io::Error::from)?;
    Ok(lock)
}

pub struct Endpoint {
    path: PathBuf,
    _lease: File,
    pub listener: UnixListener,
}

impl Endpoint {
    pub async fn open(path: PathBuf) -> io::Result<Self> {
        let lease = lock(&path)?;
        if let Ok(meta) = path.symlink_metadata() {
            if !meta.file_type().is_socket() {
                return Err(invalid("refusing to replace a non-socket"));
            }
            match UnixStream::connect(&path).await {
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(&path)?,
                _ => return Err(io::ErrorKind::AddrInUse.into()),
            }
        }
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        Ok(Self {
            path,
            _lease: lease,
            listener,
        })
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if self
            .path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}
