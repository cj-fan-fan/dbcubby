//! A server on 127.0.0.1 that speaks just enough of MySQL's protocol to log anyone in and
//! answer text queries from a script, and keeps every statement it got. For servers the tests
//! can't run (TiDB, Vitess, …): their handshake and their answers.
#![allow(dead_code)]

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

/// The reply to one statement.
pub enum Reply {
    /// A result: column names, rows (`None` is NULL).
    Rows(Vec<String>, Vec<Vec<Option<String>>>),
    Ok,
    /// An error: number, SQLSTATE, message.
    Err(u16, &'static str, String),
}

impl Reply {
    pub fn rows(cols: &[&str], rows: &[&[&str]]) -> Self {
        Reply::Rows(
            cols.iter().map(|c| (*c).to_owned()).collect(),
            rows.iter().map(|r| r.iter().map(|v| Some((*v).to_owned())).collect()).collect(),
        )
    }
}

type Script = dyn Fn(&str) -> Option<Reply> + Send + Sync;

pub struct FakeMysql {
    pub port: u16,
    /// Every statement, as sent (text queries and statements to prepare).
    pub got: Arc<Mutex<Vec<String>>>,
}

impl FakeMysql {
    /// `version`: what the handshake and `VERSION()` say. `script`: the reply to a statement,
    /// `None` for the default (a result with no rows for `SELECT` / `SHOW`, else OK).
    /// Statements to prepare are refused (error 1295), as some servers do.
    pub fn start(version: &str, script: impl Fn(&str) -> Option<Reply> + Send + Sync + 'static) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let got = Arc::new(Mutex::new(Vec::new()));
        let (log, version) = (got.clone(), version.to_owned());
        let script: Arc<Script> = Arc::new(script);
        std::thread::spawn(move || {
            for (id, s) in l.incoming().flatten().enumerate() {
                let (log, version, script) = (log.clone(), version.clone(), script.clone());
                std::thread::spawn(move || {
                    let _ = serve(s, id as u32 + 1, &version, &*script, &log);
                });
            }
        });
        Self { port, got }
    }

    pub fn got(&self) -> Vec<String> {
        self.got.lock().unwrap().clone()
    }

    /// Whether a statement starting with `prefix` (any case) was received.
    pub fn received(&self, prefix: &str) -> bool {
        self.got().iter().any(|s| s.trim_start().to_ascii_lowercase().starts_with(&prefix.to_ascii_lowercase()))
    }
}

const CAPS: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x200 | 0x2000 | 0x8000 | 0x10000 | 0x20000 | 0x40000 | 0x80000;
const AUTOCOMMIT: u16 = 0x0002;
const IN_TRANS: u16 = 0x0001;

fn send(s: &mut TcpStream, seq: u8, body: &[u8]) -> io::Result<()> {
    let n = body.len() as u32;
    let mut p = vec![(n & 0xff) as u8, ((n >> 8) & 0xff) as u8, ((n >> 16) & 0xff) as u8, seq];
    p.extend_from_slice(body);
    s.write_all(&p)
}

fn recv(s: &mut TcpStream) -> io::Result<(u8, Vec<u8>)> {
    let mut h = [0u8; 4];
    s.read_exact(&mut h)?;
    let n = h[0] as usize | (h[1] as usize) << 8 | (h[2] as usize) << 16;
    let mut b = vec![0u8; n];
    s.read_exact(&mut b)?;
    Ok((h[3], b))
}

fn lenenc(n: u64) -> Vec<u8> {
    match n {
        0..=250 => vec![n as u8],
        251..=0xffff => vec![0xfc, n as u8, (n >> 8) as u8],
        _ => {
            let mut v = vec![0xfd];
            v.extend_from_slice(&(n as u32).to_le_bytes()[..3]);
            v
        }
    }
}

fn lenstr(s: &str) -> Vec<u8> {
    let mut v = lenenc(s.len() as u64);
    v.extend_from_slice(s.as_bytes());
    v
}

fn ok(status: u16) -> Vec<u8> {
    let mut b = vec![0x00, 0, 0];
    b.extend_from_slice(&status.to_le_bytes());
    b.extend_from_slice(&[0, 0]);
    b
}

fn eof(status: u16) -> Vec<u8> {
    let mut b = vec![0xfe, 0, 0];
    b.extend_from_slice(&status.to_le_bytes());
    b
}

fn err(code: u16, state: &str, msg: &str) -> Vec<u8> {
    let mut b = vec![0xff];
    b.extend_from_slice(&code.to_le_bytes());
    b.push(b'#');
    b.extend_from_slice(state.as_bytes());
    b.extend_from_slice(msg.as_bytes());
    b
}

fn column(name: &str) -> Vec<u8> {
    let mut b = Vec::new();
    for part in ["def", "", "", "", name, name] {
        b.extend(lenstr(part));
    }
    b.push(0x0c);
    b.extend_from_slice(&33u16.to_le_bytes());
    b.extend_from_slice(&1024u32.to_le_bytes());
    b.push(0xfd);
    b.extend_from_slice(&[0, 0, 0x1f, 0, 0]);
    b
}

/// What the driver asks on its own after logging in (`SELECT @@max_allowed_packet, …`).
fn settings(q: &str) -> Reply {
    let items: Vec<String> = q.trim()[6..].split(',').map(|x| x.trim().to_owned()).collect();
    let row = items
        .iter()
        .map(|i| match i.to_ascii_lowercase() {
            x if x.contains("max_allowed_packet") => Some("16777216".to_owned()),
            x if x.contains("wait_timeout") => Some("28800".to_owned()),
            _ => None,
        })
        .collect();
    Reply::Rows(items, vec![row])
}

fn serve(mut s: TcpStream, id: u32, version: &str, script: &Script, log: &Mutex<Vec<String>>) -> io::Result<()> {
    let scramble = b"abcdefghijklmnopqrst";
    let mut h = vec![0x0a];
    h.extend_from_slice(version.as_bytes());
    h.push(0);
    h.extend_from_slice(&id.to_le_bytes());
    h.extend_from_slice(&scramble[..8]);
    h.push(0);
    h.extend_from_slice(&(CAPS as u16).to_le_bytes());
    h.push(33);
    h.extend_from_slice(&AUTOCOMMIT.to_le_bytes());
    h.extend_from_slice(&((CAPS >> 16) as u16).to_le_bytes());
    h.push(21);
    h.extend_from_slice(&[0; 10]);
    h.extend_from_slice(&scramble[8..]);
    h.push(0);
    h.extend_from_slice(b"mysql_native_password\0");
    send(&mut s, 0, &h)?;
    let (seq, _) = recv(&mut s)?;
    send(&mut s, seq + 1, &ok(AUTOCOMMIT))?;
    let mut status = AUTOCOMMIT;
    loop {
        let (_, p) = recv(&mut s)?;
        let Some((&cmd, rest)) = p.split_first() else { return Ok(()) };
        match cmd {
            0x01 => return Ok(()),
            0x03 => {
                let q = String::from_utf8_lossy(rest).into_owned();
                log.lock().unwrap().push(q.clone());
                let lower = q.trim_start().to_ascii_lowercase();
                let reply = if lower.starts_with("select @@") {
                    settings(&q)
                } else if lower.starts_with("select version()") {
                    Reply::rows(&["VERSION()"], &[&[version]])
                } else {
                    script(&q).unwrap_or_else(|| {
                        if lower.starts_with("select") || lower.starts_with("show") {
                            Reply::Rows(vec!["x".to_owned()], Vec::new())
                        } else {
                            Reply::Ok
                        }
                    })
                };
                if lower.starts_with("start transaction") || lower.starts_with("begin") {
                    status |= IN_TRANS;
                } else if lower.starts_with("commit") || lower.starts_with("rollback") {
                    status &= !IN_TRANS;
                }
                match reply {
                    Reply::Ok => send(&mut s, 1, &ok(status))?,
                    Reply::Err(code, state, msg) => send(&mut s, 1, &err(code, state, &msg))?,
                    Reply::Rows(cols, rows) => {
                        let mut seq = 1u8;
                        send(&mut s, seq, &lenenc(cols.len() as u64))?;
                        for c in &cols {
                            seq += 1;
                            send(&mut s, seq, &column(c))?;
                        }
                        seq += 1;
                        send(&mut s, seq, &eof(status))?;
                        for r in &rows {
                            let mut b = Vec::new();
                            for v in r {
                                match v {
                                    Some(v) => b.extend(lenstr(v)),
                                    None => b.push(0xfb),
                                }
                            }
                            seq += 1;
                            send(&mut s, seq, &b)?;
                        }
                        seq += 1;
                        send(&mut s, seq, &eof(status))?;
                    }
                }
            }
            0x16 => {
                log.lock().unwrap().push(String::from_utf8_lossy(rest).into_owned());
                send(&mut s, 1, &err(1295, "HY000", "This command is not supported in the prepared statement protocol yet"))?;
            }
            0x19 => {}
            0x02 | 0x0e | 0x11 | 0x1f => send(&mut s, 1, &ok(status))?,
            _ => send(&mut s, 1, &err(1047, "08S01", "Unknown command"))?,
        }
    }
}
