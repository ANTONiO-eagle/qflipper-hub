use crate::framing::{decode_frame, FramingError, MAX_FRAME};
use crate::wire::pb::{main::Content, Main};
use async_trait::async_trait;
use bytes::BytesMut;
use hub_transport::{Transport, TransportError};
use prost::Message;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore},
    time::{timeout_at, Instant},
};

#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Framing(#[from] FramingError),
    #[error(transparent)]
    Decode(#[from] prost::DecodeError),
    #[error("No active transport")]
    NoTransport,
    #[error("RPC actor closed")]
    ActorClosed,
    #[error("RPC busy; request was not sent")]
    Busy,
    #[error("RPC timed out; operation result is unknown")]
    Timeout,
    #[error("RPC device status {0}")]
    Status(i32),
    #[error("RPC protocol error: {0}")]
    Protocol(&'static str),
    #[error("RPC transfer exceeds configured limit")]
    Limit,
    #[error("Invalid device path")]
    Path,
}

pub const MAX_TRANSFER: usize = 16 * 1024 * 1024;
#[derive(Debug, Clone)]
pub enum RpcStreamEvent {
    GuiScreenFrame(Box<[u8; 1024]>),
}

struct Request {
    parts: Vec<Content>,
    start_by: Instant,
    permit: OwnedSemaphorePermit,
    reply: oneshot::Sender<Result<Vec<Content>, RpcError>>,
}

#[async_trait]
pub trait RpcClient: Send + Sync {
    async fn batch(&self, commands: Vec<Content>) -> Result<Vec<Content>, RpcError>;
    async fn call(&self, command: Content) -> Result<Vec<Content>, RpcError> {
        self.batch(vec![command]).await
    }
    fn subscribe_events(&self) -> broadcast::Receiver<RpcStreamEvent>;
}

/// A client is bound to exactly one physical session. It can never attach to a replacement link.
pub struct FlipperRpcClient {
    requests: mpsc::Sender<Request>,
    in_flight: Arc<Semaphore>,
    events: broadcast::Sender<RpcStreamEvent>,
    stop: watch::Sender<bool>,
    ended: watch::Receiver<Option<String>>,
}

impl FlipperRpcClient {
    pub fn new(link: Option<Box<dyn Transport>>) -> Self {
        let (requests, rx) = mpsc::channel(1);
        let (events, _) = broadcast::channel(1);
        let (stop, cancelled) = watch::channel(false);
        let (end, ended) = watch::channel(None);
        if let Some(link) = link {
            tokio::spawn(actor(link, rx, events.clone(), cancelled, end));
        } else {
            end.send_replace(Some("No transport".into()));
        }
        Self {
            requests,
            in_flight: Arc::new(Semaphore::new(1)),
            events,
            stop,
            ended,
        }
    }
    pub fn disconnect(&self) {
        self.stop.send_replace(true);
    }
    pub fn is_active(&self) -> bool {
        !*self.stop.borrow() && self.ended.borrow().is_none() && !self.requests.is_closed()
    }
    pub async fn ended(&self) -> String {
        let mut ended = self.ended.clone();
        let reason = ended
            .wait_for(Option::is_some)
            .await
            .map(|value| value.as_ref().unwrap().clone());
        reason.unwrap_or_else(|_| "RPC actor closed".into())
    }
}
#[async_trait]
impl RpcClient for FlipperRpcClient {
    async fn batch(&self, parts: Vec<Content>) -> Result<Vec<Content>, RpcError> {
        if !self.is_active() {
            return Err(RpcError::NoTransport);
        }
        let permit = self
            .in_flight
            .clone()
            .try_acquire_owned()
            .map_err(|_| RpcError::Busy)?;
        let (reply, result) = oneshot::channel();
        // Waiting for queue admission never extends the usable life of a command.
        self.requests
            .try_send(Request {
                parts,
                start_by: Instant::now() + Duration::from_secs(2),
                permit,
                reply,
            })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => RpcError::Busy,
                mpsc::error::TrySendError::Closed(_) => RpcError::NoTransport,
            })?;
        result.await.map_err(|_| RpcError::NoTransport)?
    }
    fn subscribe_events(&self) -> broadcast::Receiver<RpcStreamEvent> {
        self.events.subscribe()
    }
}

async fn read(link: &mut dyn Transport, buf: &mut BytesMut) -> Result<Main, RpcError> {
    loop {
        if let Some(frame) = decode_frame(buf)? {
            return Ok(Main::decode(frame)?);
        }
        let mut scratch = [0; 4096];
        let n = link.recv_bytes(&mut scratch).await?;
        if n == 0 {
            return Err(TransportError::Disconnected("End of RPC stream".into()).into());
        }
        buf.extend_from_slice(&scratch[..n]);
    }
}

fn report_unsolicited(message: Main, events: &broadcast::Sender<RpcStreamEvent>) {
    if let Some(Content::GuiScreenFrame(frame)) = message.content {
        use crate::wire::pb_gui::ScreenOrientation;
        if let Ok(mut data) = <[u8; 1024]>::try_from(frame.data) {
            match ScreenOrientation::try_from(frame.orientation) {
                Ok(ScreenOrientation::Horizontal) => {}
                Ok(ScreenOrientation::HorizontalFlip) => {
                    data.reverse();
                    for byte in &mut data {
                        *byte = byte.reverse_bits();
                    }
                }
                _ => return, // Portrait frames require a different layout.
            }
            let _ = events.send(RpcStreamEvent::GuiScreenFrame(Box::new(data)));
        }
    }
}

async fn transaction(
    link: &mut dyn Transport,
    buf: &mut BytesMut,
    events: &broadcast::Sender<RpcStreamEvent>,
    id: u32,
    parts: Vec<Content>,
) -> Result<Vec<Content>, RpcError> {
    let count = parts.len();
    if count == 0 || count > 32768 {
        return Err(RpcError::Limit);
    }
    let mut sent = 0;
    for (i, content) in parts.into_iter().enumerate() {
        let msg = Main {
            command_id: id,
            command_status: 0,
            has_next: i + 1 != count,
            content: Some(content),
        };
        let len = msg.encoded_len();
        sent += len;
        if len > MAX_FRAME || sent > MAX_TRANSFER + 4 * 1024 * 1024 {
            return Err(RpcError::Limit);
        }
        link.send_bytes(&msg.encode_length_delimited_to_vec())
            .await?;
    }
    let mut output = Vec::new();
    let mut received = 0;
    loop {
        let msg = read(link, buf).await?;
        if msg.command_id != id || matches!(msg.content, Some(Content::GuiScreenFrame(_))) {
            report_unsolicited(msg, events);
            continue;
        }
        if msg.command_status != 0 {
            return Err(RpcError::Status(msg.command_status));
        }
        received += msg.encoded_len();
        if received > MAX_TRANSFER || output.len() >= 32_768 {
            return Err(RpcError::Limit);
        }
        if let Some(content) = msg.content {
            output.push(content);
        } else if msg.has_next {
            return Err(RpcError::Protocol("unfinished response without content"));
        }
        if !msg.has_next {
            return Ok(output);
        }
    }
}

async fn actor(
    mut link: Box<dyn Transport>,
    mut rx: mpsc::Receiver<Request>,
    events: broadcast::Sender<RpcStreamEvent>,
    mut stop: watch::Receiver<bool>,
    ended: watch::Sender<Option<String>>,
) {
    let mut buf = BytesMut::with_capacity(4096);
    let mut id = 0u32;
    let reason = loop {
        let request = tokio::select! {
            biased;
            _ = stop.wait_for(|v| *v) => break "Session detached".to_owned(),
            req = rx.recv() => match req {
                Some(req) => req,
                None => break "Session owner dropped".to_owned(),
            },
            frame = read(link.as_mut(), &mut buf) => {
                match frame {
                    Ok(msg) => report_unsolicited(msg, &events),
                    Err(err) => break err.to_string(),
                }
                continue;
            }
        };
        let Request {
            parts,
            start_by,
            reply,
            permit,
        } = request;
        if reply.is_closed() {
            continue;
        }
        if Instant::now() >= start_by {
            let _ = reply.send(Err(RpcError::Busy));
            continue;
        }
        id = id.checked_add(1).unwrap_or(1);
        let seconds =
            if parts.len() > 1 || matches!(parts.first(), Some(Content::StorageReadRequest(_))) {
                180
            } else {
                6
            };
        let result = tokio::select! {
            biased;
            _ = stop.wait_for(|v| *v) => {
                let _ = reply.send(Err(RpcError::Transport(TransportError::Disconnected("Session detached during request; result unknown".into()))));
                break "Session detached".to_owned();
            }
            result = timeout_at(start_by - Duration::from_secs(2) + Duration::from_secs(seconds),
                transaction(link.as_mut(), &mut buf, &events, id, parts)) => result.unwrap_or(Err(RpcError::Timeout)),
        };
        let failure = match &result {
            Ok(_) | Err(RpcError::Status(_)) => None,
            Err(err) => Some(err.to_string()),
        };
        if failure.is_some() {
            rx.close();
        }
        drop(permit);
        let _ = reply.send(result);
        if let Some(error) = failure {
            break error;
        }
    };
    // Drop queued work immediately; close is bounded and the port is dropped before publishing end.
    drop(rx);
    let _ = tokio::time::timeout(Duration::from_millis(300), link.close()).await;
    drop(link);
    ended.send_replace(Some(reason));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{wire::pb_system, wrappers::system::SystemRpc};
    use hub_transport::TransportKind;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    struct MemoryLink(DuplexStream);
    #[async_trait]
    impl Transport for MemoryLink {
        fn kind(&self) -> TransportKind {
            TransportKind::UsbCdc {
                port: "in-memory-test".into(),
            }
        }
        fn mtu(&self) -> usize {
            4096
        }
        async fn send_bytes(&mut self, data: &[u8]) -> Result<(), TransportError> {
            self.0.write_all(data).await?;
            Ok(())
        }
        async fn recv_bytes(&mut self, buffer: &mut [u8]) -> Result<usize, TransportError> {
            Ok(self.0.read(buffer).await?)
        }
        async fn close(&mut self) -> Result<(), TransportError> {
            self.0.shutdown().await?;
            Ok(())
        }
    }
    #[tokio::test]
    async fn diagnostic_ping_works_on_an_in_memory_link_and_after_detach() {
        let (a, b) = tokio::io::duplex(4096);
        let client = FlipperRpcClient::new(Some(Box::new(MemoryLink(a))));
        let server = tokio::spawn(async move {
            let mut link = MemoryLink(b);
            let mut buffer = BytesMut::new();
            let request = read(&mut link, &mut buffer).await.unwrap();
            let Some(Content::SystemPingRequest(ping)) = request.content else {
                panic!("expected diagnostic ping")
            };
            assert_eq!(ping.data, b"test");
            let reply = Main {
                command_id: request.command_id,
                command_status: 0,
                has_next: false,
                content: Some(Content::SystemPingResponse(pb_system::PingResponse {
                    data: ping.data,
                })),
            };
            link.send_bytes(&reply.encode_length_delimited_to_vec())
                .await
                .unwrap();
            let mut byte = [0u8; 1];
            // Keep the other end open until the client explicitly detaches.
            assert_eq!(link.recv_bytes(&mut byte).await.unwrap(), 0);
        });
        assert_eq!(
            SystemRpc::new(&client).ping(b"test").await.unwrap(),
            b"test"
        );
        client.disconnect();
        assert_eq!(client.ended().await, "Session detached");
        server.await.unwrap();
        assert!(matches!(
            SystemRpc::new(&client).ping(b"test").await,
            Err(RpcError::NoTransport)
        ));
    }

    #[tokio::test]
    async fn detaching_cancels_an_inflight_write_without_replaying_it() {
        let (a, b) = tokio::io::duplex(4096);
        let client = Arc::new(FlipperRpcClient::new(Some(Box::new(MemoryLink(a)))));
        let writer = client.clone();
        let write = tokio::spawn(async move {
            writer
                .call(Content::StorageMkdirRequest(
                    crate::wire::pb_storage::MkdirRequest {
                        path: "/ext/fake-test".into(),
                    },
                ))
                .await
        });
        let mut old = MemoryLink(b);
        let mut buf = BytesMut::new();
        let msg = tokio::time::timeout(Duration::from_secs(1), read(&mut old, &mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(msg.content, Some(Content::StorageMkdirRequest(_))));
        assert!(matches!(
            SystemRpc::new(client.as_ref()).ping(b"overlap").await,
            Err(RpcError::Busy)
        ));
        client.disconnect();
        let error = tokio::time::timeout(Duration::from_secs(1), write)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("result unknown"));
        assert_eq!(client.ended().await, "Session detached");
        let mut byte = [0u8];
        assert_eq!(old.recv_bytes(&mut byte).await.unwrap(), 0);
        let (c, mut replacement) = tokio::io::duplex(4096);
        let _new_client = FlipperRpcClient::new(Some(Box::new(MemoryLink(c))));
        assert!(matches!(
            SystemRpc::new(client.as_ref()).ping(b"no replay").await,
            Err(RpcError::NoTransport)
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(40), replacement.read(&mut byte))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn ping_rejects_a_response_with_the_wrong_payload() {
        let (a, b) = tokio::io::duplex(4096);
        let client = FlipperRpcClient::new(Some(Box::new(MemoryLink(a))));
        let peer = tokio::spawn(async move {
            let mut peer = MemoryLink(b);
            let request = read(&mut peer, &mut BytesMut::new()).await.unwrap();
            let frame = Main {
                command_id: request.command_id,
                content: Some(Content::SystemPingResponse(pb_system::PingResponse {
                    data: b"wrong".to_vec(),
                })),
                ..Default::default()
            };
            peer.send_bytes(&frame.encode_length_delimited_to_vec())
                .await
                .unwrap();
        });
        assert!(matches!(
            SystemRpc::new(&client).ping(b"expected").await,
            Err(RpcError::Protocol(_))
        ));
        peer.await.unwrap();
    }
}
