use crate::framing::{decode_frame, FramingError, MAX_FRAME};
use crate::wire::pb::{main::Content, Main};
use async_trait::async_trait;
use bytes::BytesMut;
use hub_transport::{Transport, TransportError};
use prost::Message;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};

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
    TransportDropped(String),
}

enum Request {
    Call(
        Vec<Content>,
        oneshot::Sender<Result<Vec<Content>, RpcError>>,
    ),
    Link(Option<Box<dyn Transport>>, oneshot::Sender<()>),
}

#[async_trait]
pub trait RpcClient: Send + Sync {
    async fn batch(&self, commands: Vec<Content>) -> Result<Vec<Content>, RpcError>;
    async fn call(&self, command: Content) -> Result<Vec<Content>, RpcError> {
        self.batch(vec![command]).await
    }
    fn subscribe_events(&self) -> broadcast::Receiver<RpcStreamEvent>;
}

pub struct FlipperRpcClient {
    requests: mpsc::Sender<Request>,
    events: broadcast::Sender<RpcStreamEvent>,
}

impl FlipperRpcClient {
    pub fn new() -> Self {
        let (requests, rx) = mpsc::channel(8);
        let (events, _) = broadcast::channel(32);
        tokio::spawn(actor(rx, events.clone()));
        Self { requests, events }
    }
    pub async fn set_transport(&self, link: Option<Box<dyn Transport>>) -> Result<(), RpcError> {
        let (tx, rx) = oneshot::channel();
        self.requests
            .send(Request::Link(link, tx))
            .await
            .map_err(|_| RpcError::ActorClosed)?;
        rx.await.map_err(|_| RpcError::ActorClosed)
    }
}
impl Default for FlipperRpcClient {
    fn default() -> Self {
        Self::new()
    }
}
#[async_trait]
impl RpcClient for FlipperRpcClient {
    async fn batch(&self, commands: Vec<Content>) -> Result<Vec<Content>, RpcError> {
        let (tx, rx) = oneshot::channel();
        self.requests
            .send(Request::Call(commands, tx))
            .await
            .map_err(|_| RpcError::ActorClosed)?;
        rx.await.map_err(|_| RpcError::ActorClosed)?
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

enum Next {
    Request(Option<Request>),
    Incoming(Result<Main, RpcError>),
}

async fn actor(mut rx: mpsc::Receiver<Request>, events: broadcast::Sender<RpcStreamEvent>) {
    let mut link: Option<Box<dyn Transport>> = None;
    let mut buf = BytesMut::with_capacity(4096);
    let mut id = 0u32;
    loop {
        let next = if let Some(active) = &mut link {
            tokio::select! {
                req = rx.recv() => Next::Request(req),
                frame = read(active.as_mut(), &mut buf) => Next::Incoming(frame),
            }
        } else {
            Next::Request(rx.recv().await)
        };
        let error = match next {
            Next::Request(None) => break,
            Next::Request(Some(Request::Link(new, ack))) => {
                if let Some(mut old) = link.take() {
                    let _ = old.close().await;
                }
                buf.clear();
                link = new;
                let _ = ack.send(());
                None
            }
            Next::Request(Some(Request::Call(parts, reply))) => {
                if reply.is_closed() {
                    continue;
                }
                let result = if let Some(active) = &mut link {
                    id = id.checked_add(1).unwrap_or(1);
                    // A long timeout is reserved for multipart transfers, not simple input/pings.
                    let timeout = if parts.len() > 1
                        || matches!(parts.first(), Some(Content::StorageReadRequest(_)))
                    {
                        180
                    } else {
                        6
                    };
                    tokio::time::timeout(
                        Duration::from_secs(timeout),
                        transaction(active.as_mut(), &mut buf, &events, id, parts),
                    )
                    .await
                    .unwrap_or(Err(RpcError::Timeout))
                } else {
                    Err(RpcError::NoTransport)
                };
                let err = match &result {
                    Err(RpcError::NoTransport | RpcError::Status(_)) | Ok(_) => None,
                    Err(err) => Some(err.to_string()),
                };
                let _ = reply.send(result);
                err
            }
            Next::Incoming(Ok(msg)) => {
                report_unsolicited(msg, &events);
                None
            }
            Next::Incoming(Err(err)) => Some(err.to_string()),
        };
        if let Some(error) = error {
            if let Some(mut old) = link.take() {
                let _ = old.close().await;
            }
            buf.clear();
            let _ = events.send(RpcStreamEvent::TransportDropped(error));
        }
    }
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
        let client = FlipperRpcClient::new();
        assert!(matches!(
            SystemRpc::new(&client).ping(b"test").await,
            Err(RpcError::NoTransport)
        ));
        let (a, b) = tokio::io::duplex(4096);
        client
            .set_transport(Some(Box::new(MemoryLink(a))))
            .await
            .unwrap();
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
        client.set_transport(None).await.unwrap();
        server.await.unwrap();
        assert!(matches!(
            SystemRpc::new(&client).ping(b"test").await,
            Err(RpcError::NoTransport)
        ));
    }
}
