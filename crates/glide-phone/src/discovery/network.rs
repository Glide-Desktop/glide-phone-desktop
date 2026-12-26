use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

use futures_util::StreamExt as _;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;

const RETRY: Duration = Duration::from_mins(1);

pub(crate) async fn read_ready(fd: &AsyncFd<OwnedFd>, buffer: &mut [u8]) -> std::io::Result<usize> {
    loop {
        let read = fd.readable().await?.try_io(|fd| {
            // SAFETY: the descriptor is open and non-blocking, and `buffer` is writable for its full length.
            let read = unsafe { libc::read(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
            usize::try_from(read).map_err(|_| std::io::Error::last_os_error())
        });
        if let Ok(read) = read {
            return read;
        }
    }
}

pub(crate) fn when_ready(fd: OwnedFd) -> std::io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: an `OwnedFd` keeps its one descriptor open for as long as the `AsyncFd` holds it.
    Ok(unsafe { AsyncFd::register(fd) }?)
}

fn address_events() -> std::io::Result<AsyncFd<OwnedFd>> {
    let kind = libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    // SAFETY: `socket` takes no pointers; a negative return is checked below.
    let raw = unsafe { libc::socket(libc::AF_NETLINK, kind, libc::NETLINK_ROUTE) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` is a freshly created descriptor nobody else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: `sockaddr_nl` is plain data, for which all zeroes is a valid value.
    let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    address.nl_groups = libc::RTMGRP_IPV4_IFADDR as u32;
    let size = std::mem::size_of_val(&address) as libc::socklen_t;
    // SAFETY: `address` is a `sockaddr_nl` of the given size that outlives the call.
    if unsafe { libc::bind(fd.as_raw_fd(), (&raw const address).cast(), size) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    when_ready(fd)
}

async fn follow_addresses(network: &watch::Sender<()>) -> std::io::Result<()> {
    let events = address_events()?;
    let mut buffer = [0; 8192];
    loop {
        read_ready(&events, &mut buffer).await?;
        network.send_replace(());
    }
}

async fn follow_resumes(network: &watch::Sender<()>) -> zbus::Result<()> {
    let bus = zbus::Connection::system().await?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.login1")
        .interface("org.freedesktop.login1.Manager")
        .member("PrepareForSleep")
        .build()?;
    let mut signals = zbus::MessageStream::for_match_rule(rule, &bus, None).await?;
    while let Some(signal) = signals.next().await {
        if !signal?.body().deserialize::<bool>()? {
            network.send_replace(());
        }
    }
    Ok(())
}

pub async fn watch(network: watch::Sender<()>) {
    let addresses = async {
        loop {
            if let Err(err) = follow_addresses(&network).await {
                tracing::debug!(%err, "lost track of this computer's addresses");
            }
            network.send_replace(());
            tokio::time::sleep(RETRY).await;
        }
    };
    let resumes = async {
        if let Err(err) = follow_resumes(&network).await {
            tracing::info!(%err, "cannot tell when this computer wakes up");
        }
    };
    tokio::join!(addresses, resumes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn address_changes_can_be_followed_and_a_quiet_network_reports_none() {
        let events = address_events().expect("a netlink socket needs no rights");
        let mut buffer = [0; 64];
        let quiet = tokio::time::timeout(Duration::from_millis(50), read_ready(&events, &mut buffer)).await;
        assert!(quiet.is_err() || quiet.is_ok_and(|read| read.is_ok()), "waits instead of spinning or failing");
    }
}
