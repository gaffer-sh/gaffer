//! Minimal in-process HTTP server for tests.
//!
//! Both the OIDC token exchange (`oidc.rs`) and the device authorization flow
//! (`commands/login.rs`) are pure HTTP against a base URL, so they are tested
//! by pointing them at a throwaway listener rather than by abstracting `ureq`
//! behind a trait for the sake of the tests.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

/// Spin up an HTTP mock server on 127.0.0.1 that replies to each sequential
/// request with the next `(status_line, body)` pair, then exits once the list
/// is exhausted. Returns the "http://host:port" base URL.
///
/// A request beyond the list finds no listener (connection refused); tests rely
/// on that to prove a call wasn't retried.
pub fn mock_sequence(responses: Vec<(&'static str, String)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock listener");
    let addr = listener.local_addr().expect("mock listener addr");
    thread::spawn(move || {
        for (status_line, body) in responses {
            if let Ok((mut stream, _)) = listener.accept() {
                read_request(&mut stream);
                let response = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        }
    });
    format!("http://{addr}")
}

/// Read the request head and its `Content-Length` body before replying: closing
/// with unread bytes resets the connection, which ureq on macOS then reports as
/// EINVAL. Same shape as gaffer-core's `sync::read_request`; the CLI only sends
/// GETs and sized form bodies, so chunked bodies are not handled.
fn read_request(stream: &mut TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
            let body_len: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            if request.len() >= end + 4 + body_len {
                break;
            }
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => request.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

/// Serve exactly one request with the given status line and body.
pub fn mock_once(status_line: &'static str, body: String) -> String {
    mock_sequence(vec![(status_line, body)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_request_waits_for_a_body_sent_after_the_head() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.write_all(b"POST /x HTTP/1.1\r\nContent-Length: 11\r\n\r\n").unwrap();
            stream.flush().unwrap();
            thread::sleep(Duration::from_millis(100));
            stream.write_all(b"hello=world").unwrap();
        });
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_request(&mut stream);
        client.join().unwrap();
        assert!(request.ends_with("\r\n\r\nhello=world"), "{request}");
    }
}
