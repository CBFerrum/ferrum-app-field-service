//! A provider stand-in: a listener on a local port that answers by a function of the path and body, and remembers what
//! it was asked. The shipped connection descriptions are saved with its address in place of their `.invalid` base, so
//! the suites run the descriptions themselves against answers of the shape each program documents.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub type Handler = Box<dyn Fn(&str, &str) -> (u16, String) + Send + Sync>;

#[derive(Clone)]
pub struct Fake {
    pub port: u16,
    pub seen: Arc<Mutex<Vec<(String, String)>>>,
    handler: Arc<Mutex<Handler>>,
}

impl Fake {
    pub async fn start(handler: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static) -> Fake {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let fake = Fake { port: listener.local_addr().expect("its address").port(), seen: Arc::default(), handler: Arc::new(Mutex::new(Box::new(handler))) };
        let me = fake.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { return };
                let me = me.clone();
                tokio::spawn(async move {
                    let (path, body) = read(&mut s).await;
                    me.seen.lock().unwrap().push((path.clone(), body.clone()));
                    let (status, out) = (me.handler.lock().unwrap())(&path, &body);
                    let reply =
                        format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}", out.len());
                    let _ = s.write_all(reply.as_bytes()).await;
                });
            }
        });
        fake
    }

    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Calls so far.
    pub fn hits(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// Answers differently from now on.
    pub fn answer(&self, handler: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static) {
        *self.handler.lock().unwrap() = Box::new(handler);
    }
}

async fn read(s: &mut tokio::net::TcpStream) -> (String, String) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut head_end = None;
    loop {
        let n = s.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if head_end.is_none() {
            head_end = buf.windows(4).position(|w| w == b"\r\n\r\n");
        }
        if let Some(end) = head_end {
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let len =
                head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
            if buf.len() >= end + 4 + len {
                break;
            }
        }
    }
    let end = head_end.unwrap_or(buf.len());
    let head = String::from_utf8_lossy(&buf[..end]).to_string();
    let path = head.lines().next().unwrap_or_default().split_whitespace().nth(1).unwrap_or("/").to_string();
    (path, String::from_utf8_lossy(buf.get(end + 4..).unwrap_or_default()).to_string())
}
