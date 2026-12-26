//! A server that isn't the owner's: it takes everybody in, says `OK` to everything, and remembers
//! who came and what they said.
#![allow(dead_code, clippy::disallowed_methods)] // not every test file uses all of it; no words for the owner here

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub struct Stranger {
    /// `127.0.0.1:port`.
    pub addr: String,
    came: Arc<AtomicUsize>,
    heard: Arc<Mutex<Vec<u8>>>,
    door: tokio::task::JoinHandle<()>,
}

impl Stranger {
    pub async fn open() -> Stranger {
        let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = door.local_addr().unwrap().to_string();
        let (came, heard) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(Vec::new())));
        let (c, h) = (came.clone(), heard.clone());
        let door = tokio::spawn(async move {
            loop {
                let (mut line, _) = door.accept().await.unwrap();
                c.fetch_add(1, Ordering::SeqCst);
                let h = h.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0; 4096];
                    while let Ok(n @ 1..) = line.read(&mut buf).await {
                        h.lock().unwrap().extend(&buf[..n]);
                        let _ = line.write_all(b"+OK\r\n").await;
                    }
                });
            }
        });
        Stranger { addr, came, heard, door }
    }

    /// Nobody came. (Not what was said, in case somebody did: the password would be in it.)
    pub fn assert_unvisited(&self, what: &str, password: &str) {
        let said = String::from_utf8_lossy(&self.heard.lock().unwrap()).into_owned();
        let told = !password.is_empty() && said.contains(password);
        assert_eq!(self.came.load(Ordering::SeqCst), 0, "{what}: came to the stranger; the password told: {told}");
    }
}

impl Drop for Stranger {
    fn drop(&mut self) {
        self.door.abort();
    }
}
