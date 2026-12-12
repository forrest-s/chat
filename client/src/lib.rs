// connection and packet code shared by the plain client and the tui client
use serde_json::{Value, json};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

// what the network thread hands to the screen
pub enum Incoming {
    Message(String),
    Disconnected,
}

// the screen side of a connection: send packets out, receive lines to show
pub struct Connection {
    pub sender: ChatSender,
    pub incoming: mpsc::Receiver<Incoming>,
    pub encrypted: bool,
}

// hands packets to the network thread
pub struct ChatSender {
    outgoing: UnboundedSender<Value>,
}

impl ChatSender {
    // false if the message is too big to fit in a packet
    pub fn send(&self, payload: Value) -> bool {
        if encode_packet(&payload).is_none() {
            return false;
        }
        // an error only means the connection is already closed
        let _ = self.outgoing.send(payload);
        true
    }
}

// where to find the certificate authority that signed the server's certificate
fn find_ca() -> Option<String> {
    if let Ok(path) = std::env::var("CHAT_CA") {
        return Some(path);
    }
    // otherwise a ca.pem in the folder you run from
    if Path::new("ca.pem").exists() {
        return Some("ca.pem".to_string());
    }
    None
}

// connect, say hello, and start a background thread that runs the network side
pub fn connect(host: &str, port: u16, nick: &str, password: &str) -> io::Result<Connection> {
    // a small tokio runtime just for this connection
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let hello = json!({"type": "hello", "nick": nick, "password": password});
    let (outgoing, outgoing_rx) = unbounded_channel();
    let (incoming_tx, incoming) = mpsc::channel();

    let tcp = runtime.block_on(TcpStream::connect((host, port)))?;

    match find_ca() {
        Some(ca_path) => {
            // tls: only trust certificates signed by our own ca
            let connector = tls_connector(&ca_path)?;
            let name = ServerName::try_from(host.to_string())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad host name"))?;
            let tls = runtime
                .block_on(connector.connect(name, tcp))
                .map_err(|e| io::Error::other(format!("tls failed: {}", e)))?;
            spawn_network(runtime, tls, hello, outgoing_rx, incoming_tx);
            Ok(Connection {
                sender: ChatSender { outgoing },
                incoming,
                encrypted: true,
            })
        }
        None => {
            spawn_network(runtime, tcp, hello, outgoing_rx, incoming_tx);
            Ok(Connection {
                sender: ChatSender { outgoing },
                incoming,
                encrypted: false,
            })
        }
    }
}

// build a tls connector that trusts only the ca in the given file
fn tls_connector(ca_path: &str) -> io::Result<TlsConnector> {
    let mut roots = RootCertStore::empty();
    let certs = CertificateDer::pem_file_iter(ca_path)
        .map_err(|e| io::Error::other(format!("could not read {}: {}", ca_path, e)))?;
    for cert in certs {
        let cert = cert.map_err(|e| io::Error::other(format!("bad certificate: {}", e)))?;
        roots
            .add(cert)
            .map_err(|e| io::Error::other(format!("bad certificate: {}", e)))?;
    }
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

// move the runtime to its own thread so the screen code never waits on the network
fn spawn_network<S>(
    runtime: Runtime,
    stream: S,
    hello: Value,
    outgoing: UnboundedReceiver<Value>,
    incoming: mpsc::Sender<Incoming>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    thread::spawn(move || {
        runtime.block_on(run_network(stream, hello, outgoing, incoming));
    });
}

// send packets from the screen and pass server packets back, until either side closes
async fn run_network<S>(
    stream: S,
    hello: Value,
    mut outgoing: UnboundedReceiver<Value>,
    incoming: mpsc::Sender<Incoming>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];

    if let Some(packet) = encode_packet(&hello)
        && writer.write_all(&packet).await.is_err()
    {
        let _ = incoming.send(Incoming::Disconnected);
        return;
    }

    loop {
        tokio::select! {
            result = reader.read(&mut chunk) => {
                // 0 bytes or an error means the server is gone
                let n = match result {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buffer.extend_from_slice(&chunk[..n]);
                while let Some(message) = extract_packet(&mut buffer) {
                    if let Some(line) = format_message(&message) {
                        // the screen closed, nothing left to do
                        if incoming.send(Incoming::Message(line)).is_err() {
                            return;
                        }
                    }
                }
            }
            payload = outgoing.recv() => match payload {
                Some(payload) => {
                    if let Some(packet) = encode_packet(&payload)
                        && writer.write_all(&packet).await.is_err()
                    {
                        break;
                    }
                }
                // the screen side quit, close the connection cleanly
                None => {
                    let _ = writer.shutdown().await;
                    return;
                }
            }
        }
    }
    let _ = incoming.send(Incoming::Disconnected);
}

// pull one complete packet off the front of the buffer, or None if not all here yet
pub fn extract_packet(buffer: &mut Vec<u8>) -> Option<Value> {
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

// 2 byte big endian length followed by utf-8 json, None if too big for 2 bytes
pub fn encode_packet(payload: &Value) -> Option<Vec<u8>> {
    let body = payload.to_string().into_bytes();
    let length = u16::try_from(body.len()).ok()?;
    let mut packet = length.to_be_bytes().to_vec();
    packet.extend_from_slice(&body);
    Some(packet)
}

// turn a server packet into the line to show, None for packets to ignore
pub fn format_message(message: &Value) -> Option<String> {
    let nick = message["nick"].as_str().unwrap_or("?");
    match message["type"].as_str() {
        Some("chat") => Some(format!(
            "{}: {}",
            nick,
            message["message"].as_str().unwrap_or("")
        )),
        Some("join") => Some(format!("*** {} has joined the chat", nick)),
        Some("leave") => Some(format!("*** {} has left the chat", nick)),
        Some("error") => Some(format!(
            "*** {}",
            message["message"].as_str().unwrap_or("error")
        )),
        _ => None,
    }
}
