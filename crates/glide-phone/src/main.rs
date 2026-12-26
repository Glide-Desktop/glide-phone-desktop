use std::sync::Arc;

use glide_phone::client::PhoneDaemonProxyBlocking;
use glide_phone::config::PhoneConfig;
use glide_phone::daemon::start_dbus_service;
use glide_phone::discovery::bind_discovery_socket;
use glide_phone::service::PhoneService;
use glide_phone::state::run_while;
use glide_phone::ui::{PhoneApp, set_global_manager};

fn is_daemon_running() -> bool {
    let Ok(conn) = glide_bus::Connection::session() else {
        return false;
    };
    let Ok(dbus) = glide_bus::fdo::DBusProxy::new(&conn) else {
        return false;
    };
    let Ok(name) = "org.glide.Phone".try_into() else {
        return false;
    };
    dbus.name_has_owner(name).unwrap_or(false)
}

fn daemon_proxy() -> Option<PhoneDaemonProxyBlocking<'static>> {
    PhoneDaemonProxyBlocking::session().ok()
}

fn open_window() {
    let settings = glide_sdk::Settings::new("glide-phone")
        .size(960.0, 680.0)
        .min_size(520.0, 440.0)
        .single_instance("org.glide.PhoneGui")
        .chrome(glide_sdk::Chrome::Server);

    let _ = glide_sdk::run::<PhoneApp>(settings);
}

async fn accept_connections(service: Arc<PhoneService>, listener: tokio::net::TcpListener) {
    loop {
        match listener.accept().await {
            Ok((stream, peer_addr)) => {
                let s = service.clone();
                tokio::spawn(async move {
                    if let Err(err) = s.handle_incoming_connection(stream, peer_addr).await {
                        tracing::warn!(%peer_addr, %err, "phone incoming connection failed");
                    }
                });
            }
            // Out of descriptors, or a peer that hung up at once: it passes.
            Err(err) => {
                tracing::warn!(%err, "phone TCP listener failed; trying again");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    }
}

const DISCOVERY_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

async fn discover(service: Arc<PhoneService>) {
    let mut refused = false;
    loop {
        match bind_discovery_socket().await {
            Ok(udp_socket) => {
                refused = false;
                if let Err(err) = service.run_discovery(Arc::new(udp_socket), Vec::new()).await {
                    tracing::error!(%err, "phone discovery stopped; trying again");
                }
            }
            Err(err) if !refused => {
                refused = true;
                tracing::error!(%err, "phone discovery socket failed; trying again until it is free");
            }
            Err(_) => {}
        }
        tokio::time::sleep(DISCOVERY_RETRY).await;
    }
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing_subscriber::fmt::init();

    let args: Vec<String> = std::env::args().collect();

    if let Some(pos) = args.iter().position(|arg| arg == "--ring") {
        let dev_id = args.get(pos + 1).cloned().unwrap_or_default();
        if let Some(proxy) = daemon_proxy() {
            let _ = proxy.ring_phone(&dev_id);
        }
        return Ok(());
    }

    if args.iter().any(|arg| arg == "--stop") {
        if let Some(proxy) = daemon_proxy() {
            let _ = proxy.stop_alarm("");
        }
        return Ok(());
    }

    let is_daemon = args.iter().any(|arg| arg == "--daemon" || arg == "-d");

    if is_daemon && is_daemon_running() {
        return Ok(());
    }

    if !is_daemon && is_daemon_running() {
        tracing::info!("connecting to running glide-phone daemon via D-Bus");
        open_window();
        return Ok(());
    }

    let config_path = PhoneConfig::default_config_path();
    let (config, cert) = PhoneConfig::load_or_generate(&config_path)?;

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;

    let (service, listener) = rt.block_on(PhoneService::bind(config, cert))?;
    let service = Arc::new(service);

    set_global_manager(service.manager());

    // Autostart and D-Bus activation can start two daemons at once: only the one that gets
    // the bus name may run. Exit right away otherwise; returning would wait for the runtime
    // and leave a second daemon holding a TCP port without ever being reachable.
    let _dbus_conn = match rt.block_on(start_dbus_service(service.manager())) {
        Ok(connection) => connection,
        Err(err) => {
            tracing::info!(%err, "another glide-phone daemon owns org.glide.Phone; this one exits");
            std::process::exit(0);
        }
    };

    start_watchers(&rt, &service.manager());
    rt.spawn(accept_connections(service.clone(), listener));
    rt.spawn(discover(service));

    if is_daemon {
        tracing::info!("running glide-phone as background daemon");
        rt.block_on(async {
            use tokio::signal::unix::{SignalKind, signal};
            let mut terminated = signal(SignalKind::terminate())?;
            tokio::select! {
                stopped = tokio::signal::ctrl_c() => stopped,
                _ = terminated.recv() => Ok(()),
            }
        })?;
        return Ok(());
    }

    open_window();
    Ok(())
}

/// Follows this computer's state that phones mirror: media players and the clipboard.
fn start_watchers(rt: &tokio::runtime::Runtime, manager: &Arc<tokio::sync::Mutex<glide_phone::PhoneManager>>) {
    glide_phone::plugins::enable_popups();
    let network = rt.block_on(async {
        let mut manager = manager.lock().await;
        manager.enable_remote_input();
        manager.network.clone()
    });
    let manager = manager.clone();
    let _guard = rt.enter();
    rt.spawn(glide_phone::plugins::remote_media::run_exports(manager.clone(), None));
    // Replies, buttons and closing on the popups of phone notifications go back to the phone.
    rt.spawn(glide_phone::plugins::notifications::watch_popups(manager.clone()));
    let notification_manager = manager.clone();
    rt.spawn(glide_phone::plugins::send_notifications::watch(move |notification| {
        let manager = notification_manager.clone();
        tokio::spawn(async move { manager.lock().await.forward_desktop_notification(&notification) });
    }));
    // The cursor going over to a phone at a screen edge (strip events -> the phone).
    let edge_manager = manager.clone();
    rt.spawn(async move {
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        edge_manager.lock().await.enable_share_input(events);
        while let Some(event) = received.recv().await {
            if matches!(event, glide_phone::edge::Captured::Closed) {
                // Let the screens settle before the strip goes back up.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            edge_manager.lock().await.on_captured(&event);
        }
    });
    // New screenshots taken here go to the phones (when the user turned that on).
    if let Some(pictures) = glide_phone::plugins::screenshots::pictures_dir() {
        let shots_manager = manager.clone();
        rt.spawn(run_while(
            manager.clone(),
            |mgr| mgr.send_screenshots() && mgr.has_paired_connection(),
            move || {
                let manager = shots_manager.clone();
                glide_phone::plugins::screenshots::watch(pictures.clone(), move |path| {
                    let manager = manager.clone();
                    tokio::spawn(async move { manager.lock().await.screenshot_taken(&path) });
                })
            },
        ));
    }
    let mirror_manager = manager.clone();
    rt.spawn(run_while(manager.clone(), glide_phone::PhoneManager::has_paired_connection, move || {
        let broadcast = {
            let manager = mirror_manager.clone();
            move |packet| {
                let manager = manager.clone();
                tokio::spawn(async move { manager.lock().await.broadcast(&packet) });
            }
        };
        let players = broadcast.clone();
        async move {
            tokio::join!(
                glide_phone::plugins::battery::watch(broadcast.clone()),
                glide_phone::plugins::systemvolume::watch(broadcast),
                async {
                    if let Some(conn) = glide_phone::plugins::mpris::session().await {
                        glide_phone::plugins::mpris::watch(conn, players).await;
                    }
                },
            )
        }
    }));
    rt.spawn(glide_phone::discovery::network::watch(network));
    let clip_manager = manager.clone();
    rt.spawn(run_while(manager, glide_phone::PhoneManager::has_known_phone, move || {
        let (asked, manager) = (clip_manager.clone(), clip_manager.clone());
        glide_phone::plugins::clipboard::watch(
            async move || asked.lock().await.shares_clipboard_images(),
            move |clip| {
                let manager = manager.clone();
                tokio::spawn(async move {
                    let mut manager = manager.lock().await;
                    match clip {
                        glide_phone::plugins::clipboard::LocalClip::Text(text) => manager.local_clipboard_changed(text),
                        glide_phone::plugins::clipboard::LocalClip::Image(mime, bytes) => {
                            manager.local_clipboard_image(mime, bytes);
                        }
                        glide_phone::plugins::clipboard::LocalClip::UnreadImage => manager.local_clipboard_unread(),
                    }
                });
            },
        )
    }));
}
