//! The private key and its passphrase, as one line of text: what the keychain item holds and what
//! the owner copies into a password manager.
//!
//! `dbcubby-update-key-1:<minisign's encrypted secret key>:<passphrase>`
//!
//! Both are only ever in this process's memory: never an argument, never printed, never a file.

use minisign::{KeyAlgorithm, KeyPair, PublicKey, SecretKeyBox};
use zeroize::Zeroizing;

pub const PREFIX: &str = "dbcubby-update-key-1";
const COMMENT: &str = "untrusted comment: DBCubby update key";

pub struct Key {
    pair: KeyPair,
}

/// A new key: the line to keep, and the public key.
pub fn create() -> Result<(Zeroizing<String>, String), String> {
    let passphrase = passphrase()?;
    let pair = KeyPair::generate_encrypted_keypair(KeyAlgorithm::Ed25519, Some(passphrase.to_string())).map_err(|e| e.to_string())?;
    let text = Zeroizing::new(pair.sk.to_box(None).map_err(|e| e.to_string())?.into_string());
    let secret = text.lines().nth(1).ok_or("minisign 的私钥格式变了")?;
    // Its whole length at once: growing would leave copies behind.
    let mut line = Zeroizing::new(String::with_capacity(PREFIX.len() + secret.len() + passphrase.len() + 2));
    for part in [PREFIX, ":", secret, ":", &passphrase] {
        line.push_str(part);
    }
    Ok((line, pair.pk.to_base64()))
}

/// 160 bits, letters and digits that can't be taken for one another.
fn passphrase() -> Result<Zeroizing<String>, String> {
    const LETTERS: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let mut random = Zeroizing::new([0u8; 32]);
    getrandom::fill(random.as_mut()).map_err(|e| e.to_string())?;
    let mut out = Zeroizing::new(String::with_capacity(32));
    for b in random.iter() {
        out.push(LETTERS[usize::from(b % 32)] as char);
    }
    Ok(out)
}

impl Key {
    /// Opens the line [`create`] made. Says nothing of what is in it when it can't.
    pub fn open(line: &str) -> Result<Key, String> {
        let mut parts = line.trim().splitn(3, ':');
        let (Some(PREFIX), Some(secret), Some(passphrase)) = (parts.next(), parts.next(), parts.next()) else {
            return Err("这不是一份完整的密钥备份（应该是以 dbcubby-update-key-1: 开头的一行）".into());
        };
        let mut text = Zeroizing::new(String::with_capacity(COMMENT.len() + secret.len() + 2));
        for part in [COMMENT, "\n", secret, "\n"] {
            text.push_str(part);
        }
        let sk = SecretKeyBox::from_string(&text).and_then(|b| b.into_secret_key(Some(passphrase.to_owned()))).map_err(|_| "这份密钥备份解不开：少了几个字，或者改过")?;
        let pk = PublicKey::from_secret_key(&sk).map_err(|_| "这份密钥备份解不开")?;
        Ok(Key { pair: KeyPair { pk, sk } })
    }

    pub fn public(&self) -> String {
        self.pair.pk.to_base64()
    }

    /// `what` goes into the signature's trusted comment, which is signed too.
    pub fn sign(&self, bytes: &[u8], what: &str) -> Result<String, String> {
        minisign::sign(Some(&self.pair.pk), &self.pair.sk, bytes, Some(what), Some("DBCubby")).map(|s| s.to_string()).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_opens_again_and_a_damaged_one_does_not() {
        let (line, public) = create().unwrap();
        assert!(line.starts_with("dbcubby-update-key-1:") && !line.contains(['\n', ' ']));
        // Well below what a terminal takes in one line (1024).
        assert!(line.len() < 400, "{}", line.len());
        let k = Key::open(&format!("  {}\n", *line)).unwrap();
        assert_eq!(k.public(), public);
        let s = k.sign(b"x", "y").unwrap();
        minisign_verify::PublicKey::from_base64(&public).unwrap().verify(b"x", &minisign_verify::Signature::decode(&s).unwrap(), false).unwrap();

        let n = line.len();
        let mut other = line.to_string();
        other.replace_range(n - 1.., if line.ends_with('a') { "b" } else { "a" });
        for bad in ["", "x", &line[..n - 1], &line[1..], &line[..100], &other, "dbcubby-update-key-1::", "dbcubby-update-key-1:abc:def"] {
            let e = Key::open(bad).err().expect("opened");
            // The error is printed: nothing of the key may be in it.
            assert!(!e.contains(&line[30..40]) && !e.contains(&line[n - 10..]), "{e}");
        }
        assert_ne!(create().unwrap().1, public);
    }
}
