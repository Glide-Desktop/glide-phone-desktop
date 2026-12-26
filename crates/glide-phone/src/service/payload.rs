use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::PhoneService;
use crate::crypto::tls::make_client_config;
use crate::plugins::share::{SharePayload, handle_share_packet};
use crate::protocol::packet::{NetworkPacket, PACKET_TYPE_NOTIFICATION, PACKET_TYPE_SHARE_REQUEST};

const MAX_NOTIFICATION_PAYLOAD_BYTES: u64 = 512 * 1024;
const MAX_SHARE_PAYLOAD_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const PAYLOAD_CONNECT_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(3);
const PAYLOAD_IDLE_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(10);
const MAX_CONCURRENT_TRANSFERS: usize = 4;

static TRANSFERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_CONCURRENT_TRANSFERS);

impl PhoneService {
    pub(super) async fn receive_payload(
        &self, peer_addr: SocketAddr, peer_id: &str, device: &str, packet: &NetworkPacket,
    ) -> Option<Vec<u8>> {
        if packet.body.get("isCancel").and_then(serde_json::Value::as_bool).unwrap_or(false) {
            return None;
        }
        match packet.packet_type.as_str() {
            PACKET_TYPE_NOTIFICATION => {
                let (mut stream, size) =
                    self.open_payload(peer_addr, peer_id, packet, MAX_NOTIFICATION_PAYLOAD_BYTES).await?;
                read_payload(&mut stream, size).await
            }
            // Album art of a phone player (transferringAlbumArt).
            crate::plugins::remote_media::PACKET_TYPE_MPRIS => {
                let (mut stream, size) = self.open_payload(peer_addr, peer_id, packet, 8 * 1024 * 1024).await?;
                read_payload(&mut stream, size).await
            }
            // Glide only, and only from a phone that shares clipboard images.
            crate::plugins::clipboard::PACKET_TYPE_CLIPBOARD_IMAGE => {
                if !self.manager.lock().await.takes_clipboard_images(peer_id) {
                    return None;
                }
                let limit = crate::plugins::clipboard::MAX_IMAGE_BYTES as u64;
                let (mut stream, size) = self.open_payload(peer_addr, peer_id, packet, limit).await?;
                read_payload(&mut stream, size).await
            }
            PACKET_TYPE_SHARE_REQUEST => {
                let Ok(SharePayload::File { filename }) = handle_share_packet(packet) else {
                    return None;
                };
                let service = self.clone_service();
                let (peer_id, device, packet) = (peer_id.to_string(), device.to_string(), packet.clone());
                tokio::spawn(async move {
                    let Ok(_slot) = TRANSFERS.acquire().await else {
                        return;
                    };
                    service.receive_shared_file(peer_addr, &peer_id, &device, &packet, &filename).await;
                });
                None
            }
            _ => None,
        }
    }

    async fn receive_shared_file(
        &self, peer_addr: SocketAddr, peer_id: &str, device: &str, packet: &NetworkPacket, filename: &str,
    ) {
        let Some((mut stream, size)) = self.open_payload(peer_addr, peer_id, packet, MAX_SHARE_PAYLOAD_BYTES).await
        else {
            tracing::warn!(%peer_addr, "a shared file could not be fetched");
            return;
        };
        let exact = packet.payload_size.is_some_and(|raw| raw > 0);
        if let Some(target) = save_shared_file(&mut stream, size, exact, filename).await {
            announce_shared_file(&target, device);
        } else {
            tracing::warn!(%peer_addr, "a shared file did not arrive whole and was not kept");
        }
    }

    async fn open_payload(
        &self, peer_addr: SocketAddr, peer_id: &str, packet: &NetworkPacket, limit: u64,
    ) -> Option<(tokio_rustls::client::TlsStream<TcpStream>, u64)> {
        let size = packet.payload_size.and_then(|raw| u64::try_from(raw).ok()).filter(|&raw| raw > 0).unwrap_or(limit);
        if size > limit {
            return None;
        }
        let port = u16::try_from(packet.payload_transfer_info.as_ref()?.get("port")?.as_u64()?).ok()?;
        let (cert, allowed_fp) = {
            let mgr = self.manager.lock().await;
            let fp = mgr.config.paired_devices.get(peer_id).map(|p| p.fingerprint.clone()).filter(|s| !s.is_empty());
            (mgr.cert.clone(), fp)
        };
        let client_config = make_client_config(&cert, allowed_fp).ok()?;
        let connector = TlsConnector::from(Arc::new(client_config));
        let server_name = rustls::pki_types::ServerName::try_from("kdeconnect").ok()?;
        let target = SocketAddr::new(peer_addr.ip(), port);
        let stream = tokio::time::timeout(PAYLOAD_CONNECT_TIMEOUT, async move {
            let stream = TcpStream::connect(target).await.ok()?;
            connector.connect(server_name, stream).await.ok()
        })
        .await
        .ok()
        .flatten()?;
        Some((stream, size))
    }
}

async fn read_chunk(stream: &mut (impl tokio::io::AsyncRead + Unpin), chunk: &mut [u8]) -> Option<usize> {
    match tokio::time::timeout(PAYLOAD_IDLE_TIMEOUT, stream.read(chunk)).await {
        Ok(Ok(count)) => Some(count),
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => Some(0),
        _ => None,
    }
}

async fn read_payload(stream: &mut (impl tokio::io::AsyncRead + Unpin), size: u64) -> Option<Vec<u8>> {
    let size = usize::try_from(size).ok()?;
    let mut buf = Vec::with_capacity(size.min(64 * 1024));
    let mut chunk = [0u8; 8192];
    while buf.len() < size {
        let want = (size - buf.len()).min(chunk.len());
        match read_chunk(stream, &mut chunk[..want]).await? {
            0 => break,
            count => buf.extend_from_slice(&chunk[..count]),
        }
    }
    (!buf.is_empty()).then_some(buf)
}

pub(super) fn create_unique(dir: &Path, filename: &str) -> Option<(std::fs::File, PathBuf)> {
    std::fs::create_dir_all(dir).ok()?;
    let name = Path::new(filename);
    let stem = name.file_stem().and_then(|value| value.to_str()).unwrap_or("file");
    let extension = name.extension().and_then(|value| value.to_str()).unwrap_or("");
    for index in 0..1000 {
        let candidate = match (index, extension.is_empty()) {
            (0, _) => filename.to_string(),
            (_, true) => format!("{stem} ({index})"),
            (_, false) => format!("{stem} ({index}).{extension}"),
        };
        let target = dir.join(candidate);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&target) {
            Ok(file) => return Some((file, target)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    None
}

async fn save_shared_file(
    stream: &mut (impl tokio::io::AsyncRead + Unpin), size: u64, exact: bool, filename: &str,
) -> Option<PathBuf> {
    let dir = crate::plugins::screenshots::user_dir("XDG_DOWNLOAD_DIR", "Downloads")?;
    save_stream_into(stream, size, exact, &dir, filename).await
}

pub(super) async fn save_stream_into(
    stream: &mut (impl tokio::io::AsyncRead + Unpin), size: u64, exact: bool, dir: &Path, filename: &str,
) -> Option<PathBuf> {
    use std::io::Write as _;
    let (mut file, target) = create_unique(dir, filename)?;
    let mut chunk = vec![0u8; 64 * 1024];
    let mut received = 0_u64;
    let whole = loop {
        if received >= size {
            break true;
        }
        let want = usize::try_from(size - received).unwrap_or(usize::MAX).min(chunk.len());
        match read_chunk(stream, &mut chunk[..want]).await {
            Some(0) => break !exact && received > 0,
            Some(count) if file.write_all(&chunk[..count]).is_ok() => received += count as u64,
            _ => break false,
        }
    };
    drop(file);
    if whole {
        Some(target)
    } else {
        let _ = std::fs::remove_file(&target);
        None
    }
}

fn announce_shared_file(target: &Path, device: &str) {
    let summary = crate::i18n::naming(crate::i18n::Key::FileReceived, device);
    crate::plugins::announce(
        glide_sdk::system::Notification::new("glide-phone", summary)
            .body(target.display().to_string())
            .icon("folder-download"),
    );
}
