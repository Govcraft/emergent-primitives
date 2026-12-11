use crate::{Machine, Result, store::Store, transition::Processor};
use emergent_client::types::MessageType;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    env,
    path::{Path, PathBuf},
};

fn component(value: &str) -> Result<&str> {
    if value.is_empty() || value.contains('/') || matches!(value, "." | "..") {
        return Err(format!("invalid instance name {value:?}").into());
    }
    Ok(value)
}

// With socket_path = "auto" the engine names the socket <engine.name>.sock.
fn namespace(socket: &Path, runtime: &Path) -> String {
    if socket.parent() == Some(runtime)
        && let Some(name) = socket
            .file_name()
            .and_then(|f| f.to_str())
            .and_then(|f| f.strip_suffix(".sock"))
        && component(name).is_ok()
    {
        return name.to_owned();
    }
    let hash = format!(
        "{:x}",
        Sha256::digest(socket.as_os_str().as_encoded_bytes())
    );
    format!("socket-{}", &hash[..16])
}

fn state_path(name: &str) -> Result<PathBuf> {
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .ok_or("set --state, XDG_STATE_HOME or HOME")?;
    let namespace = match env::var("EMERGENT_ENGINE_NAME") {
        Ok(value) => component(&value)?.to_owned(),
        Err(env::VarError::NotPresent) => {
            let socket = env::var_os("EMERGENT_SOCKET").unwrap_or_default();
            let runtime = env::var_os("XDG_RUNTIME_DIR").unwrap_or_else(|| "/tmp".into());
            namespace(Path::new(&socket), Path::new(&runtime))
        }
        Err(error) => return Err(error.to_string().into()),
    };
    Ok(base
        .join("emergent")
        .join(namespace)
        .join(format!("{}.db", component(name)?)))
}

fn check_topics(variable: &str, topics: &[String]) -> Result<()> {
    let declared = env::var_os(variable);
    for topic in topics {
        MessageType::new(topic)?;
        if let Some(csv) = &declared
            && !csv.to_string_lossy().split(',').any(|s| s == topic)
        {
            return Err(format!("declare {topic:?} in {variable} for this handler").into());
        }
    }
    Ok(())
}

pub(crate) fn prepare(machine: impl Machine, name: &str) -> Result<Processor> {
    machine.validate()?;
    let inputs = machine.inputs();
    let mut outputs = machine.outputs();
    outputs.push(machine.common().error_as.clone());
    check_topics("EMERGENT_SUBSCRIBES", &inputs)?;
    check_topics("EMERGENT_PUBLISHES", &outputs)?;
    let unique: HashSet<_> = inputs.iter().collect();
    if unique.is_empty() || unique.len() != inputs.len() {
        return Err("specify at least one input and assign each input a single role".into());
    }
    if outputs.iter().any(|topic| unique.contains(topic)) {
        return Err("an output cannot also be an input".into());
    }
    let path = match &machine.common().state {
        Some(path) => path.clone(),
        None => state_path(name)?,
    };
    let paths: Vec<_> = machine.common().key.iter().map(|k| k.source()).collect();
    let identity =
        serde_json::to_string(&(1, name, machine.kind(), paths, machine.state_schema()))?;
    let store = Store::open(&path, &identity)?;
    Ok(Processor {
        machine: Box::new(machine),
        store,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_names_follow_auto_sockets_and_isolate_custom_paths() {
        let runtime = Path::new("/run/user/42");
        assert_eq!(namespace(&runtime.join("build.sock"), runtime), "build");
        assert_ne!(
            namespace(Path::new("/a/build.sock"), runtime),
            namespace(Path::new("/b/build.sock"), runtime)
        );
        for invalid in ["", ".", "..", "../run", "/tmp/path"] {
            assert!(component(invalid).is_err());
        }
        assert_ne!(namespace(&runtime.join("...sock"), runtime), "..");
    }
}
