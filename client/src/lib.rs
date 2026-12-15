// connection and packet code shared by the plain client and the tui client
// commands, help and line formatting live in chat_core, shared with the browser client
use chat_core::parse_event;
pub use chat_core::{
    Event, Input, Kind, Line, MAX_MESSAGE_CHARS, MIN_PASSWORD_CHARS, format_message, help_lines,
    parse_input,
};
use serde_json::{Value, json};
use socket2::{SockRef, TcpKeepalive};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

// where clients connect when no host or port is given
pub const DEFAULT_HOST: &str = "chat.modestmightweb.com";
pub const DEFAULT_PORT: u16 = 3490;

// who to be and where to connect
pub struct Args {
    pub nick: String,
    pub host: String,
    pub port: u16,
    // a code from an admin, given the first time to make an account
    pub invite: Option<String>,
}

// read [username] [host] [port], falling back to CHAT_USERNAME and the defaults above
pub fn parse_args(program: &str) -> Args {
    let mut args: Vec<String> = std::env::args().skip(1).collect();

    // --invite CODE can go anywhere, take it out before reading the rest
    let mut invite = None;
    if let Some(at) = args.iter().position(|a| a == "--invite") {
        if at + 1 >= args.len() {
            usage(program);
        }
        invite = Some(args.remove(at + 1));
        args.remove(at);
    }

    if args.len() > 3 || args.iter().any(|a| a == "-h" || a == "--help") {
        usage(program);
    }

    // username from the first argument, or CHAT_USERNAME (CHAT_NICK still works too)
    let from_env = std::env::var("CHAT_USERNAME")
        .or_else(|_| std::env::var("CHAT_NICK"))
        .ok()
        .filter(|n| !n.trim().is_empty());
    let nick = match args.first() {
        Some(n) => n.clone(),
        None => from_env.unwrap_or_else(|| usage(program)),
    };
    let host = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| DEFAULT_HOST.to_string());
    let port = match args.get(2) {
        Some(p) => p.parse().unwrap_or_else(|_| {
            eprintln!("port must be a number");
            std::process::exit(1);
        }),
        None => DEFAULT_PORT,
    };
    Args {
        nick,
        host,
        port,
        invite,
    }
}

// ask for the password, twice when making a new account so a typo doesn't lock you out
pub fn ask_password(registering: bool) -> io::Result<String> {
    if !registering {
        return rpassword::prompt_password("password: ");
    }
    let first = rpassword::prompt_password("choose a password: ")?;
    if first.chars().count() < MIN_PASSWORD_CHARS {
        return Err(io::Error::other(format!(
            "passwords need at least {} characters",
            MIN_PASSWORD_CHARS
        )));
    }
    let second = rpassword::prompt_password("same password again: ")?;
    if first != second {
        return Err(io::Error::other("the passwords didn't match"));
    }
    Ok(first)
}

fn usage(program: &str) -> ! {
    eprintln!(
        "usage: {} [username] [host] [port] [--invite CODE]",
        program
    );
    eprintln!("  --invite CODE makes your account the first time, with a code from an admin");
    eprintln!("  username defaults to the CHAT_USERNAME environment variable");
    eprintln!(
        "  host defaults to {}, port to {}",
        DEFAULT_HOST, DEFAULT_PORT
    );
    std::process::exit(1);
}

// what the network thread hands to the screen
pub enum Incoming {
    Message(Line),
    // everyone in the chat and whether you're an admin, sent once right after joining
    Users { names: Vec<String>, admin: bool },
    // the room you're in now and everyone in it, after logging in and after /join
    Room { name: String, members: Vec<String> },
    // every room and who is in it, sent whenever someone logs in, leaves or moves
    Rooms(Vec<(String, Vec<String>)>),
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
pub fn connect(
    host: &str,
    port: u16,
    nick: &str,
    password: &str,
    invite: Option<&str>,
) -> io::Result<Connection> {
    // a small tokio runtime just for this connection
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let mut hello = json!({"type": "hello", "nick": nick, "password": password});
    if let Some(code) = invite {
        hello["invite"] = json!(code);
    }
    let (outgoing, outgoing_rx) = unbounded_channel();
    let (incoming_tx, incoming) = mpsc::channel();

    let tcp = runtime.block_on(TcpStream::connect((host, port)))?;

    // probe a quiet connection so a dead server gets noticed and the router keeps it open
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(10))
        .with_retries(3);
    let _ = SockRef::from(&tcp).set_tcp_keepalive(&keepalive);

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
                    let item = match parse_event(&message) {
                        Some(Event::Message(line)) => Incoming::Message(line),
                        Some(Event::Users { names, admin, .. }) => Incoming::Users { names, admin },
                        Some(Event::Room { name, members }) => Incoming::Room { name, members },
                        Some(Event::Rooms(rooms)) => Incoming::Rooms(rooms),
                        None => continue,
                    };
                    // the screen closed, nothing left to do
                    if incoming.send(item).is_err() {
                        return;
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
