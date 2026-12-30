mod payload;
mod session;
#[cfg(test)]
mod tests;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Mutex;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::config::PhoneConfig;
use crate::crypto::cert::IdentityCert;
use crate::crypto::tls::{make_client_config, make_server_config};
use crate::discovery::udp::{DiscoveredPeer, broadcast_identity, receive_discovery_packet, send_direct_discovery};
use crate::protocol::identity::{IdentityBody, MAX_TCP_PORT, MIN_TCP_PORT, PROTOCOL_VERSION};
use crate::protocol::packet::{NetworkPacket, PACKET_TYPE_IDENTITY};
use crate::state::{DiscoveryNeeds, PhoneManager};

const MAX_PRE_TLS_IDENTITY_BYTES: usize = 8192;
const HANDSHAKE_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(10);
const ANNOUNCE_EVERY: tokio::time::Duration = tokio::time::Duration::from_secs(15);
const ANNOUNCE_AT_LEAST_EVERY: tokio::time::Duration = tokio::time::Duration::from_mins(5);
const NETWORK_SETTLES: tokio::time::Duration = tokio::time::Duration::from_secs(1);

struct Schedule {
    due: tokio::time::Instant,
    pause: tokio::time::Duration,
    away: std::collections::HashSet<String>,
    searching: bool,
}

impl Schedule {
    fn new(now: tokio::time::Instant) -> Self {
        Self { due: now, pause: ANNOUNCE_EVERY, away: std::collections::HashSet::new(), searching: false }
    }

    fn is_due(&mut self, needs: &DiscoveryNeeds, now: tokio::time::Instant) -> bool {
        if needs.searching && !self.searching {
            (self.due, self.pause) = (now, ANNOUNCE_EVERY);
        } else if !needs.away.is_subset(&self.away) {
            (self.due, self.pause) = (self.due.min(now + ANNOUNCE_EVERY), ANNOUNCE_EVERY);
        }
        self.away.clone_from(&needs.away);
        self.searching = needs.searching;
        now >= self.due
    }

    fn announced(&mut self, searching: bool, now: tokio::time::Instant) {
        self.due = now + self.pause;
        self.pause = if searching { ANNOUNCE_EVERY } else { (self.pause * 2).min(ANNOUNCE_AT_LEAST_EVERY) };
    }

    fn restart(&mut self) {
        (self.due, self.pause) = (tokio::time::Instant::now() + NETWORK_SETTLES, ANNOUNCE_EVERY);
    }
}

fn tune(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let fd = std::os::fd::AsRawFd::as_raw_fd(stream);
    for (level, option, value) in [
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
        (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 60),
        (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 15),
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 4),
        (libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, 120_000),
    ] {
        let value: libc::c_int = value;
        let size = std::mem::size_of_val(&value) as libc::socklen_t;
        // SAFETY: `fd` stays open while `stream` is borrowed, and each option reads one `c_int` of the given size.
        if unsafe { libc::setsockopt(fd, level, option, (&raw const value).cast(), size) } != 0 {
            tracing::debug!(option, err = %std::io::Error::last_os_error(), "a phone connection option was refused");
        }
    }
}

const INCOMING_CAPABILITIES: [&str; 29] = [
    "kdeconnect.battery",
    "kdeconnect.clipboard",
    "kdeconnect.clipboard.connect",
    "kdeconnect.notification",
    "kdeconnect.presenter",
    "kdeconnect.mousepad.request",
    "kdeconnect.share.request",
    "kdeconnect.findmyphone.request",
    "kdeconnect.ping",
    "kdeconnect.runcommand.request",
    "kdeconnect.mpris.request",
    "kdeconnect.mpris",
    "kdeconnect.systemvolume.request",
    "kdeconnect.notification.request",
    "kdeconnect.telephony",
    "kdeconnect.connectivity_report",
    "kdeconnect.sftp",
    "kdeconnect.digitizer.session",
    "kdeconnect.digitizer",
    "kdeconnect.contacts.response_uids_timestamps",
    "kdeconnect.contacts.response_vcards",
    "kdeconnect.sms.messages",
    "kdeconnect.mousepad.keyboardstate",
    "kdeconnect.share.request.update",
    "kdeconnect.shareinputdevices",
    "kdeconnect.systemvolume",
    "glide.files.request",
    crate::plugins::clipboard::PACKET_TYPE_CLIPBOARD_IMAGE,
    "kdeconnect.runcommand",
];

const OUTGOING_CAPABILITIES: [&str; 32] = [
    "kdeconnect.runcommand",
    "kdeconnect.runcommand.output",
    "kdeconnect.mpris",
    "kdeconnect.mpris.request",
    "kdeconnect.systemvolume",
    "kdeconnect.notification",
    "kdeconnect.telephony.request_mute",
    crate::plugins::telephony::PACKET_TYPE_GLIDE_DIAL,
    "kdeconnect.sftp.request",
    "kdeconnect.mousepad.echo",
    "kdeconnect.contacts.request_all_uids_timestamps",
    "kdeconnect.contacts.request_vcards_by_uid",
    "kdeconnect.sms.request",
    "kdeconnect.sms.request_conversations",
    "kdeconnect.sms.request_conversation",
    "glide.wol",
    "kdeconnect.mousepad.keyboardstate",
    "kdeconnect.battery",
    "kdeconnect.clipboard",
    "kdeconnect.clipboard.connect",
    "kdeconnect.notification.reply",
    "kdeconnect.notification.action",
    "kdeconnect.notification.request",
    "kdeconnect.findmyphone.request",
    "kdeconnect.ping",
    "kdeconnect.share.request",
    "kdeconnect.mousepad.request",
    "kdeconnect.shareinputdevices.request",
    "kdeconnect.systemvolume.request",
    "glide.files",
    crate::plugins::clipboard::PACKET_TYPE_CLIPBOARD_IMAGE,
    "kdeconnect.runcommand.request",
];

fn announces_usable_port(port: Option<u16>) -> bool {
    port.is_none_or(|port| (MIN_TCP_PORT..=MAX_TCP_PORT).contains(&port))
}

async fn read_plaintext_line(stream: &mut TcpStream) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err("EOF before newline in pre-TLS identity".into());
        }
        buf.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
        if buf.len() >= MAX_PRE_TLS_IDENTITY_BYTES {
            return Err("pre-TLS identity packet exceeded maximum length".into());
        }
    }
    Ok(String::from_utf8(buf)?)
}

pub struct PhoneService {
    manager: Arc<Mutex<PhoneManager>>,
    tcp_port: u16,
}

impl PhoneService {
    pub async fn bind(
        config: PhoneConfig, cert: IdentityCert,
    ) -> Result<(Self, TcpListener), Box<dyn std::error::Error + Send + Sync>> {
        let mut port = MIN_TCP_PORT;
        let listener = loop {
            match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await {
                Ok(listener) => break listener,
                Err(_) if port < MAX_TCP_PORT => {
                    port += 1;
                }
                Err(err) => return Err(Box::new(err)),
            }
        };

        let manager = Arc::new(Mutex::new(PhoneManager::new(config, cert)));
        tracing::info!(port, "phone TCP listener bound");
        Ok((Self { manager, tcp_port: port }, listener))
    }

    #[must_use]
    pub fn manager(&self) -> Arc<Mutex<PhoneManager>> {
        self.manager.clone()
    }

    #[must_use]
    pub const fn tcp_port(&self) -> u16 {
        self.tcp_port
    }

    #[must_use]
    pub fn local_identity(&self, device_id: String, device_name: String) -> IdentityBody {
        IdentityBody {
            device_id,
            device_name,
            device_type: crate::protocol::identity::DeviceType::Desktop,
            protocol_version: PROTOCOL_VERSION,
            tcp_port: Some(self.tcp_port),
            target_device_id: None,
            target_protocol_version: None,
            glide_protocol: Some(crate::protocol::identity::GLIDE_PROTOCOL),
            incoming_capabilities: INCOMING_CAPABILITIES.map(str::to_string).to_vec(),
            outgoing_capabilities: OUTGOING_CAPABILITIES.map(str::to_string).to_vec(),
        }
    }

    pub async fn run_discovery(
        &self, udp_socket: Arc<UdpSocket>, custom_ips: Vec<IpAddr>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (device_id, device_name) = {
            let mgr = self.manager.lock().await;
            (mgr.config.device_id.clone(), mgr.config.device_name.clone())
        };
        let identity = self.local_identity(device_id, device_name);
        tokio::select! {
            () = self.announce(&udp_socket, &identity, &custom_ips) => Ok(()),
            received = self.receive(&udp_socket, &identity) => received,
        }
    }

    // Keep announcing while any paired phone is away (not only when none is
    // connected), and also straight to where each one was last seen: routers often
    // drop broadcasts, and a unicast identity makes the phone dial back.
    async fn announce(&self, socket: &UdpSocket, identity: &IdentityBody, custom_ips: &[IpAddr]) {
        let (notify, mut network) = {
            let mgr = self.manager.lock().await;
            (mgr.notify.clone(), mgr.network.subscribe())
        };
        let mut mdns = None;
        let mut schedule = Schedule::new(tokio::time::Instant::now());
        loop {
            let changed = notify.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let needs = {
                let mut mgr = self.manager.lock().await;
                mgr.expire_pairings();
                mgr.expire_discovered(tokio::time::Duration::from_mins(1));
                mgr.discovery_needs()
            };
            if !needs.visible {
                mdns = None;
            }
            let looking = needs.searching || !needs.away.is_empty();
            let hidden = needs.visible && mdns.is_none();
            if schedule.is_due(&needs, tokio::time::Instant::now()) && (looking || hidden) {
                if hidden {
                    mdns = crate::discovery::mdns::announce(identity, self.tcp_port);
                }
                if looking && let Err(err) = broadcast_identity(socket, identity, custom_ips).await {
                    tracing::warn!(%err, "phone discovery broadcast failed");
                }
                for ip in needs.addresses {
                    let _ = send_direct_discovery(socket, identity, ip).await;
                }
                schedule.announced(needs.searching, tokio::time::Instant::now());
            }
            let mut wake = (looking || (needs.visible && mdns.is_none())).then_some(schedule.due);
            if needs.expiring || needs.searching {
                let soon = tokio::time::Instant::now() + ANNOUNCE_EVERY;
                wake = Some(wake.map_or(soon, |due| due.min(soon)));
            }
            tokio::select! {
                () = changed => {}
                Ok(()) = network.changed() => {
                    mdns = None;
                    schedule.restart();
                }
                () = async {
                    match wake {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {}
            }
        }
    }

    async fn receive(
        &self, udp_socket: &UdpSocket, identity: &IdentityBody,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        loop {
            if let Some(DiscoveredPeer { identity: peer_id, addr }) =
                receive_discovery_packet(udp_socket, &identity.device_id).await?
            {
                if !announces_usable_port(peer_id.tcp_port) {
                    tracing::debug!(%addr, port = ?peer_id.tcp_port, "ignoring a discovery packet with a foreign port");
                    continue;
                }
                let mut mgr = self.manager.lock().await;
                let known =
                    mgr.register_discovered(peer_id.device_id.clone(), &peer_id.device_name, peer_id.device_type);

                if !known || !mgr.answers_announcement(&peer_id.device_id, peer_id.glide_protocol.is_some()) {
                    continue;
                }

                if let Some(port) = peer_id.tcp_port.filter(|_| !mgr.is_connected(&peer_id.device_id)) {
                    mgr.mark_connecting(&peer_id.device_id);
                    drop(mgr);
                    let self_clone = self.clone_service();
                    let peer_id_clone = peer_id.device_id.clone();
                    tokio::spawn(async move {
                        if let Err(err) = self_clone.connect_to_peer(addr, port, peer_id_clone.clone()).await {
                            tracing::warn!(%addr, port, %err, "phone outgoing connection failed");
                            let mut mgr = self_clone.manager.lock().await;
                            mgr.clear_connecting(&peer_id_clone);
                        }
                    });
                } else {
                    drop(mgr);
                    if let Err(err) = send_direct_discovery(udp_socket, identity, addr.ip()).await {
                        tracing::warn!(%addr, %err, "phone discovery reply failed");
                    }
                }
            }
        }
    }

    fn clone_service(&self) -> Self {
        Self { manager: self.manager.clone(), tcp_port: self.tcp_port }
    }

    pub async fn connect_to_peer(
        &self, peer_addr: SocketAddr, tcp_port: u16, target_device_id: String,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let connect_addr = SocketAddr::new(peer_addr.ip(), tcp_port);
        let mut stream = tokio::time::timeout(HANDSHAKE_TIMEOUT, TcpStream::connect(connect_addr)).await??;
        tune(&stream);

        let (cert, allowed_fingerprint, conn_pkt) = {
            let mgr = self.manager.lock().await;
            let fp = mgr
                .config
                .paired_devices
                .get(&target_device_id)
                .map(|p| p.fingerprint.clone())
                .filter(|s| !s.is_empty());
            let pkt =
                IdentityBody::new_connection_packet(&mgr.config.device_id, &mgr.config.device_name, &target_device_id)?;
            (mgr.cert.clone(), fp, pkt)
        };

        let raw_identity = conn_pkt.serialize()?;
        stream.write_all(raw_identity.as_bytes()).await?;
        stream.flush().await?;

        let server_config = make_server_config(&cert, allowed_fingerprint)?;
        let acceptor = TlsAcceptor::from(Arc::new(server_config));
        let tls_stream = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await??;

        let peer_cert =
            tls_stream.get_ref().1.peer_certificates().and_then(|certs| certs.first()).map(|c| c.as_ref().to_vec());

        self.handle_connection_stream(tls_stream, connect_addr, peer_cert, &target_device_id, PROTOCOL_VERSION, None)
            .await
    }

    pub async fn handle_incoming_connection(
        &self, mut stream: TcpStream, peer_addr: SocketAddr,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Strangers can open connections and say nothing; only so many may wait at a time.
        static HANDSHAKES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);
        let handshake = HANDSHAKES.try_acquire()?;
        tune(&stream);
        let line = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_plaintext_line(&mut stream)).await??;
        let pre_tls_pkt = NetworkPacket::parse(&line)?;
        if pre_tls_pkt.packet_type != PACKET_TYPE_IDENTITY {
            return Err("expected identity packet before TLS".into());
        }
        let pre_tls_identity = IdentityBody::from_packet(&pre_tls_pkt)?;
        if pre_tls_identity.target_protocol_version.is_some_and(|version| version != PROTOCOL_VERSION) {
            return Err("target protocol version mismatch".into());
        }

        let (cert, allowed_fingerprint) = {
            let mgr = self.manager.lock().await;
            if let Some(target) = &pre_tls_identity.target_device_id
                && target != &mgr.config.device_id
            {
                return Err("target device ID mismatch".into());
            }
            let fp = mgr
                .config
                .paired_devices
                .get(&pre_tls_identity.device_id)
                .map(|p| p.fingerprint.clone())
                .filter(|s| !s.is_empty());
            (mgr.cert.clone(), fp)
        };

        let client_config = make_client_config(&cert, allowed_fingerprint)?;
        let connector = TlsConnector::from(Arc::new(client_config));
        let server_name = rustls::pki_types::ServerName::try_from("kdeconnect")?;
        let tls_stream = tokio::time::timeout(HANDSHAKE_TIMEOUT, connector.connect(server_name, stream)).await??;

        let peer_cert =
            tls_stream.get_ref().1.peer_certificates().and_then(|certs| certs.first()).map(|c| c.as_ref().to_vec());

        self.handle_connection_stream(
            tls_stream,
            peer_addr,
            peer_cert,
            &pre_tls_identity.device_id,
            pre_tls_identity.protocol_version,
            Some(handshake),
        )
        .await
    }
}
