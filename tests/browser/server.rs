//! A small web server for the test pages, with a few addresses that behave badly.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct Server {
    pub port: u16,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Server {
    pub fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let log = log.clone();
                std::thread::spawn(move || answer(stream, &log));
            }
        });
        Server { port, asked }
    }

    pub fn url(&self, page: &str) -> String {
        format!("http://127.0.0.1:{}/{page}", self.port)
    }

    /// How often an address was asked for since `forget`.
    pub fn asked_for(&self, path: &str) -> usize {
        self.asked.lock().unwrap().iter().filter(|p| *p == path).count()
    }

    pub fn forget(&self) {
        self.asked.lock().unwrap().clear();
    }
}

fn answer(mut stream: TcpStream, log: &Mutex<Vec<String>>) -> Option<()> {
    let mut lines = BufReader::new(stream.try_clone().ok()?);
    let mut first = String::new();
    lines.read_line(&mut first).ok()?;
    let path = first.split(' ').nth(1)?.to_string();
    let (mut signed_in, mut length) = (false, 0);
    loop {
        let mut line = String::new();
        if lines.read_line(&mut line).ok()? <= 2 {
            break;
        }
        let line = line.to_lowercase();
        signed_in |= line.starts_with("authorization:");
        length = line.strip_prefix("content-length:").and_then(|n| n.trim().parse().ok()).unwrap_or(length);
    }
    lines.take(length).read_to_end(&mut Vec::new()).ok()?;
    log.lock().unwrap().push(path.clone());

    let html = "text/html; charset=utf-8";
    let mut reply = |status: &str, kind: &str, more: &str, body: &[u8]| {
        let head = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n{more}\r\n", body.len());
        stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(body)).ok()
    };
    let (page, query) = path.trim_start_matches('/').split_once('?').unwrap_or((path.trim_start_matches('/'), ""));
    match page {
        "slow" => {
            std::thread::sleep(Duration::from_secs(2));
            reply("200 OK", html, "", b"<title>Slow</title><p>slow page here")
        }
        // Shows a part and goes on loading.
        "never" => {
            let start = format!("HTTP/1.1 200 OK\r\nContent-Type: {html}\r\n\r\n<title>Never</title><p>first part<button>Early</button>{}", " ".repeat(2000));
            stream.write_all(start.as_bytes()).ok()?;
            std::thread::sleep(Duration::from_secs(40));
            Some(())
        }
        "auth" if signed_in => reply("200 OK", html, "", b"<title>In</title>inside"),
        "auth" => {
            let ask = format!("WWW-Authenticate: Basic realm=\"lab{query}\"\r\n");
            reply("401 Unauthorized", html, &ask, b"<title>No</title>need login")
        }
        "get" => reply("200 OK", "application/octet-stream", "Content-Disposition: attachment; filename=\"file.bin\"\r\n", &[7; 800]),
        "moved" => reply("302 Found", html, "Location: /plain.html\r\n", b""),
        "text" => reply("200 OK", "text/plain", "", b"plain words\nsecond line"),
        _ => match std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/browser/pages").join(page)) {
            Ok(body) => reply("200 OK", if page.ends_with(".pdf") { "application/pdf" } else { html }, "", &body),
            Err(_) => reply("404 Not Found", html, "", b"nothing here"),
        },
    }
}
