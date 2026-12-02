//! Offload the durable commit of newly created session metadata without
//! changing the existing write format or acknowledging before fsync.
use anyhow::Result;
use std::path::PathBuf;

#[derive(Clone, Default)]
pub(super) struct Writer {
    #[cfg(target_family = "wasm")]
    slot: std::sync::Arc<tokio::sync::Mutex<bool>>,
}

impl Writer {
    pub(super) async fn save(&self, path: PathBuf, contents: String) -> Result<()> {
        #[cfg(not(target_family = "wasm"))]
        return crate::blocking::run(move || {
            crate::config::save_private(&path, contents.as_bytes())
        })
        .await?;
        #[cfg(target_family = "wasm")]
        {
            let slot = self.slot.clone();
            // Once a request is in the mailbox, the commit and its reply
            // stay paired even if the request's original caller disconnects.
            tokio::spawn(async move {
                let mut legacy = slot.lock().await;
                if !*legacy {
                    use anyhow::Context;
                    let directory = path
                        .parent()
                        .and_then(|path| path.to_str())
                        .context("invalid directory for a new session")?;
                    let instance = worker::start("session-meta-write", &[directory.to_owned()])
                        .map_err(anyhow::Error::msg)?;
                    if serde_json::from_slice::<bool>(&wait_for_reply(&instance).await?)? {
                        return send_write(&instance, contents)
                            .await?
                            .map_err(anyhow::Error::msg);
                    }
                    *legacy = true;
                }
                // Older Hosts provide no writable background preopen.
                crate::config::save_private(&path, contents.as_bytes())
            })
            .await?
        }
    }
}

#[cfg(target_family = "wasm")]
use genet_wasi::wit::genehub::host::worker;

#[cfg(target_family = "wasm")]
async fn send_write(
    instance: &worker::Instance,
    contents: String,
) -> Result<std::result::Result<(), String>> {
    let header = serde_json::to_vec(&contents.len())?;
    let send = |packet: &[u8]| instance.send(packet).map_err(anyhow::Error::msg);
    send(&header)?;
    // Acknowledge one chunk at a time. This keeps the message queue bounded
    // for existing metadata records of any size.
    for chunk in contents.as_bytes().chunks(256 * 1024) {
        wait_for_reply(instance).await?;
        send(chunk)?;
    }
    let reply = wait_for_reply(instance).await?;
    Ok(serde_json::from_slice(&reply)?)
}

#[cfg(target_family = "wasm")]
async fn wait_for_reply(instance: &worker::Instance) -> Result<Vec<u8>> {
    loop {
        if let Some(reply) = instance.receive().map_err(anyhow::Error::msg)? {
            return Ok(reply);
        }
        genet_wasi::poll::idle().await;
    }
}

#[cfg(target_family = "wasm")]
pub(crate) async fn run(directory: &str) -> Result<()> {
    use anyhow::bail;

    async fn receive() -> Result<Vec<u8>> {
        loop {
            if let Some(packet) = worker::receive().map_err(anyhow::Error::msg)? {
                return Ok(packet);
            }
            genet_wasi::poll::idle().await;
        }
    }
    let ready = wasi::filesystem::preopens::get_directories()
        .into_iter()
        .any(|(_, path)| path == directory);
    worker::send(&serde_json::to_vec(&ready)?).map_err(anyhow::Error::msg)?;
    if ready {
        let length: usize = serde_json::from_slice(&receive().await?)?;
        let mut contents = Vec::new();
        while contents.len() < length {
            worker::send(&[]).map_err(anyhow::Error::msg)?;
            let chunk = receive().await?;
            if chunk.is_empty() || chunk.len() > length - contents.len() {
                bail!("invalid metadata commit payload");
            }
            contents.extend_from_slice(&chunk);
        }
        let path = std::path::Path::new(directory).join("meta.json");
        let result =
            crate::config::save_private(&path, &contents).map_err(|error| format!("{error:#}"));
        worker::send(&serde_json::to_vec(&result)?).map_err(anyhow::Error::msg)?;
    }
    Ok(())
}
