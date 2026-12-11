// packet code shared by the plain client and the tui client
use serde_json::Value;
use std::io::Read;
use std::net::TcpStream;

// keep reading until one whole packet is in the buffer, None if the server closed
pub fn get_next_packet(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Option<Value> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(message) = extract_packet(buffer) {
            return Some(message);
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    }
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
