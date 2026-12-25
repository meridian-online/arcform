//! A web server on a free local port, for tests that fetch: what each address answers can be
//! changed while it runs, and it keeps what it was asked and what it sent.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Default)]
struct Page {
    /// What each request gets in turn; the last goes on being given.
    answers: Vec<(u16, String)>,
    headers: Vec<(String, String)>,
    /// Send the head of the answer and then nothing.
    stalls: bool,
}

#[derive(Default)]
struct Seen {
    pages: BTreeMap<String, Page>,
    asked: Vec<String>,
    sent: Vec<String>,
}

/// A local web server that answers any number of requests, several at once.
pub struct Site {
    pub url: String,
    seen: Arc<Mutex<Seen>>,
}

impl Site {
    pub fn start() -> Site {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Seen::default()));
        let shared = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let seen = Arc::clone(&shared);
                std::thread::spawn(move || answer(stream, &seen));
            }
        });
        Site { url, seen }
    }

    /// Answer `path` with `status` and `body` from now on. A 200's `ETag` is made from its
    /// body, and a request that holds the tag already gets a 304.
    pub fn page(&self, path: &str, status: u16, body: &str) {
        self.pages(path, &[(status, body)]);
    }

    /// Answer `path` with each of `answers` in turn, and then the last of them.
    pub fn pages(&self, path: &str, answers: &[(u16, &str)]) {
        let mut seen = self.seen.lock().unwrap();
        seen.pages.entry(path.to_string()).or_default().answers = answers
            .iter()
            .map(|(status, body)| (*status, body.to_string()))
            .collect();
    }

    /// Send the header `name: value` with each answer for `path`.
    pub fn header(&self, path: &str, name: &str, value: &str) {
        let mut seen = self.seen.lock().unwrap();
        let page = seen.pages.entry(path.to_string()).or_default();
        page.headers.push((name.to_string(), value.to_string()));
    }

    /// Answer `path` with the head of a 200 and then send nothing more.
    pub fn stall(&self, path: &str) {
        self.page(path, 200, "never sent");
        let mut seen = self.seen.lock().unwrap();
        seen.pages.get_mut(path).unwrap().stalls = true;
    }

    /// The paths asked for since the last call, in order.
    pub fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.seen.lock().unwrap().asked)
    }

    /// The paths answered with a 200 and a body since the last call, in order.
    pub fn sent(&self) -> Vec<String> {
        std::mem::take(&mut self.seen.lock().unwrap().sent)
    }
}

fn tag_of(body: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    body.hash(&mut hasher);
    format!("\"{:016x}\"", hasher.finish())
}

fn answer(mut stream: TcpStream, seen: &Mutex<Seen>) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(n) if n > 0 => raw.extend_from_slice(&buf[..n]),
            _ => return,
        }
    }
    // The body is read too: closing on unread bytes can cost the client the answer.
    let head_ends = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let mut unread = String::from_utf8_lossy(&raw[..head_ends])
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, length)| length.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .saturating_sub(raw.len() - head_ends);
    while unread > 0 {
        match stream.read(&mut buf) {
            Ok(n) if n > 0 => unread = unread.saturating_sub(n),
            _ => return,
        }
    }
    let raw = String::from_utf8_lossy(&raw[..head_ends]).to_string();
    let mut words = raw.split_whitespace();
    let method = words.next().unwrap_or_default().to_string();
    let path = words.next().unwrap_or_default().to_string();
    let held = raw.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("if-none-match")
            .then(|| value.trim().to_string())
    });

    let (head, body, stalls) = {
        let mut seen = seen.lock().unwrap();
        seen.asked.push(path.clone());
        let page = seen.pages.entry(path.clone()).or_default();
        let (status, body) = match page.answers.len() {
            0 => (404, String::new()),
            1 => page.answers[0].clone(),
            _ => page.answers.remove(0),
        };
        let mut headers = page.headers.clone();
        let stalls = page.stalls;
        let tag = tag_of(&body);
        let (status, body) = match status {
            200 if held.as_deref() == Some(tag.as_str()) => (304, String::new()),
            other => (other, body),
        };
        if matches!(status, 200 | 304) {
            headers.push(("ETag".to_string(), tag));
        }
        if status == 200 && method != "HEAD" && !stalls {
            seen.sent.push(path);
        }
        let mut head = format!("HTTP/1.1 {status} Answer\r\nConnection: close\r\n");
        if status != 304 {
            head += &format!("Content-Length: {}\r\n", body.len());
        }
        for (name, value) in headers {
            head += &format!("{name}: {value}\r\n");
        }
        (head + "\r\n", body, stalls)
    };
    let _ = stream.write_all(head.as_bytes());
    if stalls {
        // Longer than any test waits, and ended with the test's process.
        std::thread::sleep(Duration::from_secs(60));
    } else if method != "HEAD" {
        let _ = stream.write_all(body.as_bytes());
    }
}
