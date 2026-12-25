use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{Framed, LinesCodec};

use crate::protocol::packet::NetworkPacket;

pub const MAX_PACKET_BYTES: usize = 4 * 1024 * 1024;
/// `MAX_BYTES` in the phone app's `IdentityPacket.kt`.
pub const GLIDE_PHONE_MAX_BYTES: usize = 512 * 1024;

pub struct PacketStream<S> {
    framed: Framed<S, LinesCodec>,
    send_limit: usize,
}

impl<S> PacketStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    #[must_use]
    pub fn new(stream: S) -> Self {
        Self { framed: Framed::new(stream, LinesCodec::new_with_max_length(MAX_PACKET_BYTES)), send_limit: usize::MAX }
    }

    /// Glide phones hang up on a longer line ([`GLIDE_PHONE_MAX_BYTES`]), so it is never sent.
    pub const fn limit_sent(&mut self, bytes: usize) {
        self.send_limit = bytes;
    }

    pub async fn send_packet(
        &mut self, packet: &NetworkPacket,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let serialized = packet.serialize()?;
        let trimmed = serialized.trim_end_matches('\n');
        if trimmed.len() >= self.send_limit {
            tracing::warn!(kind = %packet.packet_type, bytes = trimmed.len(), "not sent: too long for the phone");
            return Ok(());
        }
        self.framed.send(trimmed.to_string()).await?;
        Ok(())
    }

    pub async fn next_packet(&mut self) -> Result<Option<NetworkPacket>, Box<dyn std::error::Error + Send + Sync>> {
        match self.framed.next().await {
            Some(Ok(line)) => {
                let packet = NetworkPacket::parse(&line)?;
                Ok(Some(packet))
            }
            Some(Err(err)) => Err(Box::new(err)),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_packet_the_phone_would_hang_up_on_is_left_out() {
        let (ours, theirs) = tokio::io::duplex(1024 * 1024);
        let (mut ours, mut theirs) = (PacketStream::new(ours), PacketStream::new(theirs));
        ours.limit_sent(GLIDE_PHONE_MAX_BYTES);
        let clip = |text: &str| crate::create_clipboard_packet(text, 1);
        ours.send_packet(&clip(&"я".repeat(300 * 1024))).await.unwrap();
        ours.send_packet(&clip("short")).await.unwrap();
        assert_eq!(theirs.next_packet().await.unwrap().unwrap().body["content"], "short");
    }
}
