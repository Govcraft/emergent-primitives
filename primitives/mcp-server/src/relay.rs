//! Local stdio adapter. Cursor persistence belongs on this side of the
//! protocol. A server receiving an absent or null cursor always starts now.
use crate::{
    catalog::digest,
    config::invalid,
    local::{lock, private_parent},
};
use rmcp::{ErrorData, model::ErrorCode};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufRead, Read, Write},
    path::Path,
    thread,
};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::mpsc,
};

const MAX_REQUEST: u64 = 256 * 1024;
const MAX_CHECKPOINTS: usize = 1024;

pub struct Checkpoints<'a> {
    _lease: File,
    path: &'a Path,
    socket: &'a Path,
    saved: BTreeMap<String, String>,
    streams: BTreeMap<String, String>,
}

impl<'a> Checkpoints<'a> {
    pub fn open(path: &'a Path, socket: &'a Path) -> io::Result<Self> {
        let lease = lock(path)?;
        let saved: BTreeMap<String, String> = match path.symlink_metadata() {
            Ok(m) if m.is_file() && m.len() <= 1024 * 1024 => {
                serde_json::from_reader(File::open(path)?)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            _ => return Err(invalid("invalid checkpoint file")),
        };
        if saved.len() > MAX_CHECKPOINTS || saved.values().any(|s| s.len() > 512) {
            return Err(invalid("invalid checkpoint data"));
        }
        Ok(Self {
            _lease: lease,
            path,
            socket,
            saved,
            streams: BTreeMap::new(),
        })
    }

    pub fn outgoing(&mut self, frame: &mut Value) -> Result<(), ErrorData> {
        match frame["method"].as_str() {
            Some("events/stream") if !frame["id"].is_null() && frame["params"].is_object() => {
                let id = frame["id"].to_string();
                let arguments = frame["params"]
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let mut key = json!([self.socket, frame["params"]["name"], arguments]);
                key.sort_all_objects();
                let key = digest(&key);
                if self.streams.contains_key(&id) || self.streams.values().any(|v| v == &key) {
                    return Err(ErrorData::new(
                        ErrorCode(-32025),
                        "Use separate checkpoints for simultaneous identical subscriptions",
                        Some(json!({"limit":"streamsPerCheckpoint","max":1})),
                    ));
                }
                let reserved = self
                    .streams
                    .values()
                    .filter(|k| !self.saved.contains_key(*k))
                    .count();
                if !self.saved.contains_key(&key) && self.saved.len() + reserved >= MAX_CHECKPOINTS
                {
                    return Err(ErrorData::new(
                        ErrorCode(-32025),
                        "Checkpoint capacity exceeded",
                        Some(json!({"limit":"checkpoints","max":MAX_CHECKPOINTS})),
                    ));
                }
                if frame["params"]["cursor"].is_null()
                    && let Some(cursor) = self.saved.get(&key)
                {
                    frame["params"]["cursor"] = json!(cursor);
                }
                self.streams.insert(id, key);
            }
            Some("notifications/cancelled") => {
                self.streams
                    .remove(&frame["params"]["requestId"].to_string());
            }
            _ => {}
        }
        Ok(())
    }

    /// Call only after successfully flushing this frame to the client.
    pub fn flushed(&mut self, frame: &Value) -> io::Result<()> {
        if !frame["id"].is_null() {
            self.streams.remove(&frame["id"].to_string());
            return Ok(());
        }
        let params = &frame["params"];
        let id = params["_meta"]["io.modelcontextprotocol/subscriptionId"].to_string();
        let Some(key) = self.streams.get(&id) else {
            return Ok(());
        };
        if frame["method"] == "notifications/events/terminated" {
            self.streams.remove(&id);
            return Ok(());
        }
        if !matches!(
            frame["method"].as_str(),
            Some(
                "notifications/events/active"
                    | "notifications/events/heartbeat"
                    | "notifications/events/event"
            )
        ) {
            return Ok(());
        }
        let Some(cursor) = params["cursor"].as_str() else {
            return Ok(());
        };
        if self
            .saved
            .get(key)
            .is_some_and(|previous| previous == cursor)
        {
            return Ok(());
        }
        self.saved.insert(key.clone(), cursor.to_owned());
        let dir = private_parent(self.path)?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        serde_json::to_writer(tmp.as_file_mut(), &self.saved)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.path)?;
        File::open(dir)?.sync_all()
    }
}

// A blocking terminal read cannot be cancelled. A dedicated thread lets the
// relay exit on remote EOF even if the MCP host leaves stdin open.
fn input() -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel(8);
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        loop {
            let mut bytes = Vec::new();
            let read = (&mut stdin)
                .take(MAX_REQUEST + 1)
                .read_until(b'\n', &mut bytes);
            let item = match read {
                Ok(0) => break,
                Ok(_) if bytes.ends_with(b"\n") => Ok(bytes),
                Ok(_) => Err(invalid("invalid or oversized MCP request")),
                Err(e) => Err(e),
            };
            if sender.blocking_send(item).is_err() {
                break;
            }
        }
    });
    receiver
}

pub async fn run(socket: &Path, checkpoint: Option<&Path>) -> io::Result<()> {
    private_parent(socket)?;
    let mut checkpoints = checkpoint
        .map(|path| Checkpoints::open(path, socket))
        .transpose()?;
    let connection = UnixStream::connect(socket).await?;
    if connection.peer_cred()?.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let (reader, mut writer) = connection.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut requests = input();
    let mut out = io::stdout().lock();
    loop {
        tokio::select! {
            request = requests.recv() => {
                let Some(request) = request else { return writer.shutdown().await; };
                let mut bytes = request?;
                if let Some(store) = &mut checkpoints {
                    let mut frame: Value = serde_json::from_slice(&bytes)?;
                    if let Err(error) = store.outgoing(&mut frame) {
                        let response = json!({"jsonrpc":"2.0","id":frame["id"],"error":error});
                        writeln!(out, "{response}")?;
                        out.flush()?;
                        continue;
                    }
                    bytes = serde_json::to_vec(&frame)?;
                    bytes.push(b'\n');
                }
                writer.write_all(&bytes).await?;
            }
            line = lines.next_line() => {
                let Some(line) = line? else { return Ok(()); };
                writeln!(out,"{line}")?;
                out.flush()?;
                if let Some(store) = &mut checkpoints {
                    store.flushed(&serde_json::from_str(&line)?)?;
                }
            }
        }
    }
}
