//! File ownership, durable appends and read-only verification.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use acton_audit::{
    ChainHead, Entry, TRAIL_ID_SUFFIX, TrailId, claim_trail, read_trail_id, verify_next,
    write_trail_id,
};
use serde_json::Value;

fn sidecar(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(TRAIL_ID_SUFFIX);
    name.into()
}

fn missing_identity() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "missing .trail identity file")
}

/// Validate every line under the sidecar's identity. A torn final write must
/// stop the writer even if all that is missing is the newline delimiter.
fn scan(file: &File, id: TrailId) -> io::Result<ChainHead> {
    let mut head = ChainHead::for_trail(id);
    let mut reader = BufReader::new(file);
    let mut bytes = Vec::new();
    for line in 1.. {
        bytes.clear();
        if reader.read_until(b'\n', &mut bytes)? == 0 {
            break;
        }
        if !bytes.ends_with(b"\n") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("incomplete audit entry on line {line}"),
            ));
        }
        // Deserialization diagnostics may contain the value of a secret.
        let entry: Entry = serde_json::from_slice(&bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid audit entry on line {line}"),
            )
        })?;
        head = verify_next(&head, &entry, line)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    }
    Ok(head)
}

/// A shared lock prevents verification from racing a cooperating writer.
/// Opening read-only avoids creating a trail on a mistyped path.
pub(crate) fn verify(path: &Path) -> io::Result<ChainHead> {
    let file = File::open(path)?;
    file.try_lock_shared().map_err(io::Error::from)?;
    let id = read_trail_id(&sidecar(path))?.ok_or_else(missing_identity)?;
    scan(&file, id)
}

/// The claimed Unix file handle stays open from the first read to the last sync.
pub(crate) struct Trail {
    file: File,
    head: ChainHead,
}

impl Trail {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let identity = sidecar(path);
        if !path.try_exists()? {
            if identity.try_exists()? {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "audit trail missing beside existing identity file",
                ));
            }
            // claim_trail can create a file using the process umask. Ensure a
            // new trail starts private even under a permissive umask.
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
        }
        let file = claim_trail(path).map_err(io::Error::other)?;
        let id = match read_trail_id(&identity)? {
            Some(id) => id,
            None if file.metadata()?.len() == 0 => {
                let id = TrailId::new();
                write_trail_id(&identity, &id)?;
                file.sync_all()?;
                File::open(
                    path.parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or(Path::new(".")),
                )?
                .sync_all()?;
                id
            }
            None => return Err(missing_identity()),
        };
        // scan consumes the claimed descriptor up to EOF. Subsequent writes
        // use that same descriptor so reopening a replaced path cannot redirect them.
        let head = scan(&file, id)?;
        Ok(Self { file, head })
    }

    pub(crate) fn append(&mut self, message: Value) -> io::Result<()> {
        let entry = Entry::seal(&self.head, message).map_err(io::Error::other)?;
        let mut bytes = serde_json::to_vec(&entry)?;
        bytes.push(b'\n');
        self.file.write_all(&bytes)?;
        self.file.sync_all()?;
        self.head.hash = entry.hash;
        self.head.sequence = entry.sequence;
        self.head.entries += 1;
        Ok(())
    }
}
