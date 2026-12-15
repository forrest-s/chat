// the two ways a client connects: a tcp or tls stream with length prefixed packets,
// or a websocket from the browser with one json packet per message
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket};
use serde_json::Value;
use std::io;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

// websockets get a ping this often, and are dropped after two intervals with nothing heard
pub const PING_INTERVAL: Duration = Duration::from_secs(30);

pub trait Transport {
    // the next packet, Ok(None) when the client hung up
    // has to be safe to cancel, the main loop drops it whenever something else happens first
    async fn next_packet(&mut self) -> io::Result<Option<Value>>;

    // send one encoded packet, as made by encode_packet
    async fn write_packet(&mut self, packet: &[u8]) -> io::Result<()>;

    // called every PING_INTERVAL, an error means the client is gone
    async fn check_alive(&mut self) -> io::Result<()>;
}

// a plain tcp or tls stream: 2 byte big endian length, then json
pub struct StreamTransport<S> {
    stream: S,
    // bytes read but not yet a whole packet
    buffer: Vec<u8>,
}

impl<S> StreamTransport<S> {
    pub fn new(stream: S) -> Self {
        StreamTransport {
            stream,
            buffer: Vec::new(),
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Transport for StreamTransport<S> {
    async fn next_packet(&mut self) -> io::Result<Option<Value>> {
        let mut chunk = [0u8; 4096];
        loop {
            // a packet may already be waiting, several can arrive in one read
            if let Some(message) = extract_packet(&mut self.buffer) {
                return Ok(Some(message));
            }
            // read is safe to cancel, and the buffer keeps anything already read
            match self.stream.read(&mut chunk).await {
                Ok(0) => return Ok(None),
                // a client quitting without tls's goodbye message, same as hanging up
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(e),
                Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
            }
        }
    }

    async fn write_packet(&mut self, packet: &[u8]) -> io::Result<()> {
        self.stream.write_all(packet).await?;
        self.stream.flush().await
    }

    // tcp keepalive does this job
    async fn check_alive(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// a websocket from the browser, the websocket itself marks where each packet ends
pub struct WsTransport {
    socket: WebSocket,
    // when anything last came from the client, pongs included
    last_heard: Instant,
}

impl WsTransport {
    pub fn new(socket: WebSocket) -> Self {
        WsTransport {
            socket,
            last_heard: Instant::now(),
        }
    }
}

impl Transport for WsTransport {
    async fn next_packet(&mut self) -> io::Result<Option<Value>> {
        loop {
            let message = match self.socket.recv().await {
                None => return Ok(None),
                Some(Err(e)) => return Err(io::Error::other(e)),
                Some(Ok(message)) => message,
            };
            self.last_heard = Instant::now();
            match message {
                // a bad packet becomes Null and gets ignored, same as over tcp
                Message::Text(text) => {
                    return Ok(Some(
                        serde_json::from_str(text.as_str()).unwrap_or(Value::Null),
                    ));
                }
                Message::Close(_) => return Ok(None),
                // pings are answered for us, pongs only count as hearing from the client
                _ => {}
            }
        }
    }

    async fn write_packet(&mut self, packet: &[u8]) -> io::Result<()> {
        // same json without the 2 byte length in front
        let json = std::str::from_utf8(&packet[2..]).map_err(io::Error::other)?;
        self.socket
            .send(Message::Text(json.into()))
            .await
            .map_err(io::Error::other)
    }

    // a phone that locked or lost signal never says goodbye, so ping and wait for an answer
    async fn check_alive(&mut self) -> io::Result<()> {
        if self.last_heard.elapsed() > PING_INTERVAL * 2 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "stopped answering pings",
            ));
        }
        self.socket
            .send(Message::Ping(Bytes::new()))
            .await
            .map_err(io::Error::other)
    }
}

// 2 byte big endian length followed by utf-8 json, None if too big for 2 bytes
pub fn encode_packet(payload: &Value) -> Option<Vec<u8>> {
    let body = payload.to_string().into_bytes();
    let length = u16::try_from(body.len()).ok()?;
    let mut packet = length.to_be_bytes().to_vec();
    packet.extend_from_slice(&body);
    Some(packet)
}

// pull one complete packet off the front of the buffer, or None if not all here yet
fn extract_packet(buffer: &mut Vec<u8>) -> Option<Value> {
    if buffer.len() < 2 {
        return None;
    }
    let length = u16::from_be_bytes([buffer[0], buffer[1]]) as usize;
    if buffer.len() < 2 + length {
        return None;
    }
    let body: Vec<u8> = buffer.drain(..2 + length).skip(2).collect();
    // a bad packet becomes Null and gets ignored
    Some(serde_json::from_slice(&body).unwrap_or(Value::Null))
}
