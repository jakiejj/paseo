use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_et_websocket::{dial, Bridge, ByteStream, DialOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{
    handshake::server::{Request, Response},
    Message,
};

const SAFETY_TIMEOUT: Duration = Duration::from_secs(4);

struct Fixture(UnixStream);

impl ByteStream for Fixture {
    fn read(&self, bytes: &mut [u8]) -> io::Result<usize> {
        (&self.0).read(bytes)
    }

    fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        (&self.0).write_all(bytes)
    }

    fn close(&self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

fn fixture() -> (Bridge, tokio::net::UnixStream) {
    let (bytes, peer) = UnixStream::pair().unwrap();
    peer.set_nonblocking(true).unwrap();
    (
        Bridge::attach(Fixture(bytes)).unwrap(),
        tokio::net::UnixStream::from_std(peer).unwrap(),
    )
}

#[tokio::test]
async fn upgrades_on_the_injected_stream_and_transfers_text_and_binary() {
    timeout(SAFETY_TIMEOUT, async {
        let (bridge, peer) = fixture();
        let server = tokio::spawn(async move {
            let mut ws = tokio_tungstenite::accept_hdr_async(
                peer,
                |request: &Request, mut response: Response| {
                    assert_eq!(request.uri().path(), "/ws");
                    assert_eq!(request.headers()["x-paseo-fixture"], "expected");
                    assert_eq!(request.headers()["sec-websocket-protocol"], "paseo-test");
                    response
                        .headers_mut()
                        .insert("sec-websocket-protocol", "paseo-test".parse().unwrap());
                    Ok(response)
                },
            )
            .await
            .unwrap();
            assert_eq!(
                ws.next().await.unwrap().unwrap(),
                Message::text("paseo hello")
            );
            ws.send(Message::text("paseo hello response"))
                .await
                .unwrap();
            let bytes = Message::binary(vec![0, 255, 8]);
            assert_eq!(ws.next().await.unwrap().unwrap(), bytes);
            ws.send(bytes).await.unwrap();
        });
        let mut socket = dial(
            bridge,
            &DialOptions {
                port: 6767,
                headers: vec![("x-paseo-fixture".into(), "expected".into())],
                subprotocols: vec!["paseo-test".into()],
                max_message_bytes: 4096,
            },
        )
        .await
        .unwrap();
        socket.send(Message::text("paseo hello")).await.unwrap();
        assert_eq!(
            socket.next().await.unwrap().unwrap(),
            Message::text("paseo hello response")
        );
        let bytes = Message::binary(vec![0, 255, 8]);
        socket.send(bytes.clone()).await.unwrap();
        assert_eq!(socket.next().await.unwrap().unwrap(), bytes);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn independently_cancels_a_websocket_handshake_waiting_for_a_reply() {
    timeout(SAFETY_TIMEOUT, async {
        let (bridge, mut peer) = fixture();
        let cancellation = bridge.cancellation();
        let opening = tokio::spawn(async move { dial(bridge, &DialOptions::default()).await });
        let mut request = [0; 4];
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"GET ");
        cancellation.cancel();
        cancellation.cancel();
        assert!(opening.await.unwrap().is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn independently_cancels_blocked_reads_and_backpressured_writes() {
    timeout(SAFETY_TIMEOUT, async {
        let (bridge, mut peer) = fixture();
        let cancellation = bridge.cancellation();
        let (mut read, mut write) = tokio::io::split(bridge);
        let writing =
            tokio::spawn(async move { write.write_all(&vec![42; 4 * 1024 * 1024]).await });
        let reading = tokio::spawn(async move {
            let mut response = [0];
            read.read_exact(&mut response).await
        });
        let mut marker = [0];
        peer.read_exact(&mut marker).await.unwrap();
        assert_eq!(marker, [42]);
        assert!(
            !writing.is_finished(),
            "the transport must backpressure the large write"
        );
        assert!(!reading.is_finished(), "the peer has not replied");
        cancellation.cancel();
        assert!(writing.await.unwrap().is_err());
        assert!(reading.await.unwrap().is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejects_oversized_frames_without_putting_an_unbounded_frame_on_the_tunnel() {
    timeout(SAFETY_TIMEOUT, async {
        let (bridge, peer) = fixture();
        let server = tokio::spawn(async move {
            let mut ws = tokio_tungstenite::accept_async(peer).await.unwrap();
            ws.send(Message::binary(vec![0; 256])).await.unwrap();
        });
        let mut socket = dial(
            bridge,
            &DialOptions {
                max_message_bytes: 64,
                ..DialOptions::default()
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            socket.send(Message::binary(vec![0; 256])).await,
            Err(tokio_tungstenite::tungstenite::Error::WriteBufferFull(_))
        ));
        assert!(matches!(
            socket.next().await.unwrap(),
            Err(tokio_tungstenite::tungstenite::Error::Capacity(_))
        ));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn upgrade_failure_does_not_expose_response_body() {
    timeout(SAFETY_TIMEOUT, async {
        let (bridge, mut peer) = fixture();
        let server = tokio::spawn(async move {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(peer.read_u8().await.unwrap());
                assert!(request.len() <= 4096);
            }
            peer.write_all(
                b"HTTP/1.1 401 Authentication required\r\nContent-Length: 13\r\n\r\nnot-for-logs!",
            )
            .await
            .unwrap();
        });
        let result = dial(bridge, &DialOptions::default()).await;
        assert_eq!(
            result.err().unwrap().to_string(),
            "Paseo WebSocket upgrade failed"
        );
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn synchronous_socket_can_read_send_and_cancel_from_separate_threads() {
    use paseo_et_websocket::NativeSocket;
    use std::sync::Arc;

    timeout(SAFETY_TIMEOUT, async {
        let (bytes, peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let peer = tokio::net::UnixStream::from_std(peer).unwrap();
        let server = tokio::spawn(async move {
            let mut ws = tokio_tungstenite::accept_async(peer).await.unwrap();
            assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("hello"));
            ws.send(Message::binary(vec![0, 255])).await.unwrap();
            assert!(matches!(ws.next().await, None | Some(Err(_))));
        });
        let socket = Arc::new(NativeSocket::new());
        let connecting = socket.clone();
        tokio::task::spawn_blocking(move || {
            connecting.connect(Fixture(bytes), DialOptions::default())
        })
        .await
        .unwrap()
        .unwrap();
        let (consumed, first_read) = tokio::sync::oneshot::channel();
        let reading = socket.clone();
        let read = tokio::task::spawn_blocking(move || {
            assert_eq!(
                reading.read().unwrap().unwrap(),
                Message::binary(vec![0, 255])
            );
            consumed.send(()).unwrap();
            assert!(reading.read().unwrap().is_none());
        });
        let writing = socket.clone();
        tokio::task::spawn_blocking(move || writing.send(Message::text("hello")))
            .await
            .unwrap()
            .unwrap();
        // The peer waits for disconnect, so the second read can finish only after close.
        first_read.await.unwrap();
        socket.close();
        socket.close();
        read.await.unwrap();
        server.await.unwrap();
    })
    .await
    .unwrap();
}
