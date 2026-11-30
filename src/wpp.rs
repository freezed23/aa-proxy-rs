use crate::mitm::WifiConnectStatus::WifiConnectStatus;
use protobuf::Message;
use std::io::{self, ErrorKind};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::{timeout_at, Instant};

pub(crate) const HEADER_LEN: usize = 4;
const STAGE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub(crate) enum MessageId {
    WifiStartRequest = 1,
    WifiInfoRequest = 2,
    WifiInfoResponse = 3,
    WifiConnectStatus = 6,
    WifiStartResponse = 7,
    WifiPingRequest = 8,
    WifiPingResponse = 9,
}

pub(crate) async fn read_stage(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    expected: MessageId,
) -> io::Result<()> {
    // The same deadline covers partial reads, keepalives, and blocked writes.
    let deadline = Instant::now() + STAGE_TIMEOUT;
    let timed_out = || io::Error::new(ErrorKind::TimedOut, "WPP stage deadline expired");
    timeout_at(deadline, async {
        loop {
            if Instant::now() >= deadline {
                return Err(timed_out());
            }
            let mut header = [0; HEADER_LEN];
            stream.read_exact(&mut header).await?;
            let len = usize::from(u16::from_be_bytes([header[0], header[1]]));
            let id = u16::from_be_bytes([header[2], header[3]]);
            let mut payload = vec![0; len];
            stream.read_exact(&mut payload).await?;
            match id {
                id if id == MessageId::WifiPingRequest as u16 => {
                    header[2..].copy_from_slice(&(MessageId::WifiPingResponse as u16).to_be_bytes());
                    stream.write_all(&header).await?;
                    stream.write_all(&payload).await?;
                    log::debug!("WPP replied to WifiPingRequest while waiting for {expected:?}");
                }
                id if id == MessageId::WifiPingResponse as u16 => {}
                id if id == expected as u16 => {
                    if expected == MessageId::WifiConnectStatus {
                        let status = WifiConnectStatus::parse_from_bytes(&payload)
                            .map_err(|_| {
                                io::Error::new(ErrorKind::InvalidData, "invalid WifiConnectStatus protobuf")
                            })?
                            .status();
                        if status != 0 {
                            return Err(io::Error::other(format!(
                                "phone reported Wi-Fi status={status}"
                            )));
                        }
                    }
                    return Ok(());
                }
                _ => {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!("expected {expected:?}, received WPP message ID {id}"),
                    ));
                }
            }
        }
    })
    .await
    .map_err(|_| timed_out())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, DuplexStream};

    async fn send_frame(phone: &mut DuplexStream, id: u8, payload: &[u8]) {
        phone
            .write_all(&[0, payload.len() as u8, 0, id])
            .await
            .unwrap();
        phone.write_all(payload).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn pings_keep_the_current_stage_and_echo_payload() {
        let (mut proxy, mut phone) = duplex(64);
        let bootstrap = async {
            for expected in [
                MessageId::WifiInfoRequest,
                MessageId::WifiStartResponse,
                MessageId::WifiConnectStatus,
            ] {
                read_stage(&mut proxy, expected).await.unwrap();
            }
        };
        let handset = async {
            for (id, payload) in [(2, &[][..]), (7, &[24, 0][..]), (6, &[8, 0][..])] {
                send_frame(&mut phone, 8, &[8, 127]).await;
                let mut pong = [0; 6];
                phone.read_exact(&mut pong).await.unwrap();
                assert_eq!(pong, [0, 2, 0, 9, 8, 127]);
                send_frame(&mut phone, 9, &[]).await;
                send_frame(&mut phone, id, payload).await;
            }
        };
        tokio::join!(bootstrap, handset);
    }

    #[tokio::test]
    async fn out_of_order_status_fails_without_advancing() {
        let (mut proxy, mut phone) = duplex(32);
        send_frame(&mut phone, 6, &[8, 0]).await;
        let error = read_stage(&mut proxy, MessageId::WifiStartResponse)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("received WPP message ID 6"));
    }

    #[tokio::test]
    async fn connect_status_uses_the_protobuf_field() {
        let (mut proxy, mut phone) = duplex(32);
        send_frame(&mut phone, 6, &[16, 42, 8, 0]).await;
        read_stage(&mut proxy, MessageId::WifiConnectStatus)
            .await
            .unwrap();
        send_frame(
            &mut phone,
            6,
            &[8, 253, 255, 255, 255, 255, 255, 255, 255, 255, 1],
        )
        .await;
        let error = read_stage(&mut proxy, MessageId::WifiConnectStatus)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("status=-3"));
    }

    #[tokio::test]
    async fn missing_or_malformed_status_fails() {
        let (mut proxy, mut phone) = duplex(32);
        for payload in [&[][..], &[16, 0], &[8, 128], &[10, 1, 0]] {
            send_frame(&mut phone, 6, payload).await;
            let error = read_stage(&mut proxy, MessageId::WifiConnectStatus)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pings_and_partial_frames_share_one_deadline() {
        let (mut proxy, mut phone) = duplex(32);
        let started = Instant::now();
        let wait = read_stage(&mut proxy, MessageId::WifiStartResponse);
        let handset = async {
            for _ in 0..2 {
                tokio::time::sleep(Duration::from_secs(20)).await;
                send_frame(&mut phone, 8, &[]).await;
                let mut pong = [0; HEADER_LEN];
                phone.read_exact(&mut pong).await.unwrap();
                assert_eq!(pong, [0, 0, 0, 9]);
            }
            phone.write_all(&[0, 1, 0, 7]).await.unwrap();
        };
        let (result, ()) = tokio::join!(wait, handset);
        assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
        let elapsed = started.elapsed();
        assert!(elapsed >= STAGE_TIMEOUT && elapsed < STAGE_TIMEOUT + Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn blocked_ping_reply_shares_the_stage_deadline() {
        let (mut proxy, mut phone) = duplex(4);
        let wait = read_stage(&mut proxy, MessageId::WifiConnectStatus);
        let handset = send_frame(&mut phone, 8, &[8, 127]);
        let (result, ()) = tokio::join!(wait, handset);
        assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
    }
}
