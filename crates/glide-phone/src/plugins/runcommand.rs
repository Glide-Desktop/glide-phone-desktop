//! `kdeconnect.runcommand`: commands of this computer the phone can run (KDE Connect's
//! `RunCommand` plugin), with their output streamed back as `kdeconnect.runcommand.output`.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::sync::Mutex;

use crate::protocol::packet::NetworkPacket;
use crate::state::PacketSender;

pub const PACKET_TYPE_RUNCOMMAND: &str = "kdeconnect.runcommand";
pub const PACKET_TYPE_RUNCOMMAND_REQUEST: &str = "kdeconnect.runcommand.request";
pub const PACKET_TYPE_RUNCOMMAND_OUTPUT: &str = "kdeconnect.runcommand.output";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub name: String,
    pub command: String,
}

/// The saved commands; keys are stable random ids, as KDE Connect uses.
#[derive(Debug, Default)]
pub struct Commands {
    path: Option<PathBuf>,
    pub entries: BTreeMap<String, Command>,
    /// Running children by output id, so "stop" can end them.
    running: Arc<Mutex<HashMap<u32, u32>>>,
}

static NEXT_RUN: AtomicU32 = AtomicU32::new(1);

impl Commands {
    #[must_use]
    pub fn load(path: Option<PathBuf>) -> Self {
        let entries = path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self { path, entries, running: Arc::default() }
    }

    fn save(&self) {
        if let Some(path) = &self.path
            && let Ok(text) = serde_json::to_string_pretty(&self.entries)
        {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Err(err) = glide_config::write_atomic(path, text.as_bytes(), 0o600) {
                tracing::warn!(%err, "could not save the phone commands");
            }
        }
    }

    pub fn add(&mut self, name: &str, command: &str) -> String {
        let key = format!("{:016x}", rand_u64());
        self.entries
            .insert(key.clone(), Command { name: name.trim().to_string(), command: command.trim().to_string() });
        self.save();
        key
    }

    pub fn remove(&mut self, key: &str) -> bool {
        let removed = self.entries.remove(key).is_some();
        if removed {
            self.save();
        }
        removed
    }

    /// The list packet: `commandList` is a JSON string, as KDE Connect sends it.
    #[must_use]
    pub fn list_packet(&self) -> NetworkPacket {
        let list = serde_json::to_string(&self.entries).unwrap_or_else(|_| "{}".into());
        NetworkPacket::new(PACKET_TYPE_RUNCOMMAND, json!({ "commandList": list, "canAddCommand": true }))
    }

    /// Handles a phone's request. Returns true when it asked to set commands up here.
    pub fn handle_request(&self, packet: &NetworkPacket, sender: Option<&PacketSender>) -> bool {
        let body = &packet.body;
        if body.get("requestCommandList").and_then(serde_json::Value::as_bool).unwrap_or(false)
            && let Some(sender) = sender
        {
            let _ = sender.send(self.list_packet());
        }
        if let Some(key) = body.get("key").and_then(serde_json::Value::as_str)
            && let Some(command) = self.entries.get(key)
        {
            self.run(command.command.clone(), sender.cloned());
        }
        if body.get("stop").and_then(serde_json::Value::as_bool).unwrap_or(false) {
            self.stop_all();
        }
        body.get("setup").and_then(serde_json::Value::as_bool).unwrap_or(false)
    }

    fn run(&self, command: String, sender: Option<PacketSender>) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let running = self.running.clone();
        tokio::spawn(async move {
            let id = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
            let send = |body: serde_json::Value| {
                if let Some(sender) = &sender {
                    let _ = sender.send(NetworkPacket::new(PACKET_TYPE_RUNCOMMAND_OUTPUT, body));
                }
            };
            send(json!({ "commandStarted": true, "id": id, "command": command }));
            if running.lock().await.len() >= MAX_RUNNING {
                tracing::warn!("too many phone commands running; refusing another");
                send(json!({ "commandFinished": true, "id": id, "success": false }));
                return;
            }
            let child = tokio::process::Command::new("sh")
                .arg("-c")
                .arg(&command)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                // Own process group, so "stop" ends the command's children too.
                .process_group(0)
                .spawn();
            let Ok(mut child) = child else {
                send(json!({ "commandFinished": true, "id": id, "success": false }));
                return;
            };
            if let Some(pid) = child.id() {
                running.lock().await.insert(id, pid);
            }
            let stdout = child.stdout.take().map(BufReader::new);
            let stderr = child.stderr.take().map(BufReader::new);
            tokio::join!(pump(stdout, sender.clone(), id, "stdout"), pump(stderr, sender.clone(), id, "stderr"));
            // Forget the pid before reaping, so stop never signals a reused one.
            running.lock().await.remove(&id);
            let success = child.wait().await.is_ok_and(|status| status.success());
            send(json!({ "commandFinished": true, "id": id, "success": success }));
        });
    }

    /// Ends every running command (the phone's "stop" button).
    pub fn stop_all(&self) {
        let running = self.running.clone();
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        tokio::spawn(async move {
            for pid in running.lock().await.values() {
                if let Ok(pid) = i32::try_from(*pid) {
                    // SAFETY: kill(2) on the process group of a child we spawned and haven't
                    // reaped yet (it leaves `running` before wait() reaps it).
                    unsafe {
                        libc::kill(-pid, libc::SIGTERM);
                    }
                }
            }
        });
    }
}

const MAX_RUNNING: usize = 8;
const MAX_LINES: usize = 5000;
const MAX_LINE_BYTES: usize = 4096;

/// Glide only: the phone's own actions, which this computer can run (lock, torch, ...). The
/// phone offers them with these same packets the other way round.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PhoneAction {
    pub key: String,
    pub name: String,
}

/// The phone's `kdeconnect.runcommand` list (`commandList` is a JSON string, as KDE sends it).
#[must_use]
pub fn parse_phone_actions(body: &serde_json::Value) -> Option<Vec<PhoneAction>> {
    let list = body.get("commandList")?;
    let parsed: serde_json::Value = match list {
        serde_json::Value::String(text) if text.len() <= 64 * 1024 => serde_json::from_str(text).ok()?,
        serde_json::Value::Object(_) => list.clone(),
        _ => return None,
    };
    let mut actions: Vec<PhoneAction> = parsed
        .as_object()?
        .iter()
        .filter(|(key, _)| !key.is_empty() && key.len() <= 64)
        .filter_map(|(key, entry)| {
            let name: String = entry.get("name")?.as_str()?.chars().filter(|c| !c.is_control()).take(80).collect();
            Some(PhoneAction { key: key.clone(), name })
        })
        .take(32)
        .collect();
    actions.sort_by(|a, b| a.name.cmp(&b.name));
    Some(actions)
}

#[must_use]
pub fn phone_list_request() -> NetworkPacket {
    NetworkPacket::new(PACKET_TYPE_RUNCOMMAND_REQUEST, json!({ "requestCommandList": true }))
}

#[must_use]
pub fn phone_run_request(key: &str) -> NetworkPacket {
    NetworkPacket::new(PACKET_TYPE_RUNCOMMAND_REQUEST, json!({ "key": key }))
}

/// Forwards each output line as its own `commandOutput` packet: at most `MAX_LINES` lines of
/// `MAX_LINE_BYTES` each, and whatever the encoding. Reads to the end, so the command never blocks
/// on a full pipe.
async fn pump<R: tokio::io::AsyncRead + Unpin>(
    output: Option<BufReader<R>>, sender: Option<PacketSender>, id: u32, stream: &str,
) {
    let Some(mut output) = output else { return };
    let mut sent = 0;
    let mut cut = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!((&mut output).take(MAX_LINE_BYTES as u64).read_until(b'\n', &mut line).await, Ok(1..)) {
            return;
        }
        let rest_of_a_cut_line = cut;
        cut = !line.ends_with(b"\n");
        if rest_of_a_cut_line || sent == MAX_LINES {
            continue;
        }
        sent += 1;
        let text = String::from_utf8_lossy(&line);
        let mut text = text.trim_end_matches(['\r', '\n']);
        if line.len() == MAX_LINE_BYTES {
            text = text.trim_end_matches('\u{FFFD}'); // the character the cut went through
        }
        if let Some(sender) = &sender {
            let _ = sender.send(NetworkPacket::new(
                PACKET_TYPE_RUNCOMMAND_OUTPUT,
                json!({ "commandOutput": true, "id": id, stream: [text] }),
            ));
        }
    }
}

fn rand_u64() -> u64 {
    use ring::rand::SecureRandom as _;
    let mut bytes = [0u8; 8];
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    u64::from_le_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn output_of_any_encoding_and_length_is_read_to_the_end() {
        let mut output = b"caf\xe9\r\n".to_vec();
        output.extend("я".repeat(MAX_LINE_BYTES).bytes());
        output.extend(b"\n\nlast");
        let (sender, mut sent) = tokio::sync::mpsc::unbounded_channel();
        pump(Some(BufReader::new(output.as_slice())), Some(sender), 1, "stdout").await;
        let lines: Vec<String> = std::iter::from_fn(|| sent.try_recv().ok())
            .map(|packet| packet.body["stdout"][0].as_str().unwrap().to_string())
            .collect();
        assert_eq!(lines, ["caf\u{FFFD}", &"я".repeat(MAX_LINE_BYTES / 2), "", "last"]);
    }
}
