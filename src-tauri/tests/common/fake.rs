//! Servers on 127.0.0.1 that keep what they are sent: a Redis that only logs in, and an SSH server
//! that forwards. For tests about which server gets which password.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{PrivateKey, PublicKey};
use russh::server::{Auth, ChannelOpenHandle, Config, Handler, Msg, Session};
use russh::Channel;

/// A server that speaks just enough Redis to log in, and keeps every command it got.
pub struct Fake {
    pub port: u16,
    pub got: Arc<Mutex<Vec<Vec<String>>>>,
    hold: Arc<AtomicBool>,
}

impl Fake {
    pub fn start() -> Self {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let got = Arc::new(Mutex::new(Vec::new()));
        let hold = Arc::new(AtomicBool::new(false));
        let (log, wait) = (got.clone(), hold.clone());
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let (log, wait) = (log.clone(), wait.clone());
                std::thread::spawn(move || serve(s, &log, &wait));
            }
        });
        Self { port, got, hold }
    }

    /// `true`: logins wait for their answer until `false`.
    pub fn hold(&self, on: bool) {
        self.hold.store(on, Ordering::SeqCst);
    }

    /// How many commands other than logging in and greeting it got since the last call.
    pub fn work(&self) -> usize {
        let mut g = self.got.lock().unwrap();
        let n = g.iter().filter(|c| c[0].eq_ignore_ascii_case("DBSIZE") || c[0].eq_ignore_ascii_case("INFO") && c.len() > 1).count();
        g.retain(|c| c[0].eq_ignore_ascii_case("AUTH"));
        n
    }

    /// The passwords sent to this server, each once.
    pub fn passwords(&self) -> Vec<String> {
        let mut v: Vec<String> = self.got.lock().unwrap().iter().filter(|c| c[0].eq_ignore_ascii_case("AUTH")).filter_map(|c| c.last().cloned()).collect();
        v.sort();
        v.dedup();
        v
    }
}

fn serve(s: TcpStream, log: &Mutex<Vec<Vec<String>>>, hold: &AtomicBool) -> Option<()> {
    let mut out = s.try_clone().ok()?;
    let mut r = BufReader::new(s);
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let n: usize = line.trim().strip_prefix('*')?.parse().ok()?;
        let mut cmd = Vec::new();
        for _ in 0..n {
            let mut len = String::new();
            r.read_line(&mut len).ok()?;
            let mut b = vec![0; len.trim().strip_prefix('$')?.parse::<usize>().ok()? + 2];
            r.read_exact(&mut b).ok()?;
            b.truncate(b.len() - 2);
            cmd.push(String::from_utf8_lossy(&b).into_owned());
        }
        let reply: &[u8] = match cmd[0].to_uppercase().as_str() {
            "PING" => b"+PONG\r\n",
            "HELLO" => b"-ERR unknown command\r\n",
            "INFO" => b"$21\r\nredis_version:7.2.0\r\n\r\n",
            _ => b"+OK\r\n",
        };
        let login = cmd[0].eq_ignore_ascii_case("AUTH");
        log.lock().unwrap().push(cmd);
        while login && hold.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        out.write_all(reply).ok()?;
    }
}

/// An SSH server anybody may log in to, which connects where it is told on this computer.
pub struct FakeSsh {
    pub port: u16,
    pub key: PublicKey,
}

impl FakeSsh {
    pub async fn start() -> Self {
        // Only for this run and this computer.
        let mut seed = [0; 32];
        seed[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&seed));
        let public = key.public_key().clone();
        let config = Arc::new(Config { keys: vec![key], ..Default::default() });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                let config = config.clone();
                tokio::spawn(async move {
                    if let Ok(running) = russh::server::run_stream(config, s, Forward).await {
                        let _ = running.await;
                    }
                });
            }
        });
        Self { port, key: public }
    }
}

struct Forward;

impl Handler for Forward {
    type Error = russh::Error;

    async fn auth_password(&mut self, _: &str, _: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        _: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        let mut to = tokio::net::TcpStream::connect(("127.0.0.1", port as u16)).await?;
        reply.accept().await;
        tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut channel.into_stream(), &mut to).await;
        });
        Ok(())
    }
}
