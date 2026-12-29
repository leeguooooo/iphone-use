//! Other computers whose agents may drive this daemon's phone.
//!
//! `iphone-use hosts invite` (bearer only) mints a one-time code; `iphone-use
//! hosts add` on the other computer trades it at `POST /pair/host` for a grant of
//! its own: a random bearer token the agent API accepts like the agent token,
//! except on the routes that hand out or manage credentials. The password and
//! the agent token never leave this Mac, and each grant is revoked alone.
//!
//! Only a keyed hash of each token is kept (`<state dir>/host-grants.json`). The
//! key covers the daemon secret and the control password, so changing the
//! password ends every grant.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// How long an invite stays valid.
pub const INVITE_TTL: Duration = Duration::from_secs(600);
const MAX_INVITES: usize = 8;
const MAX_GRANTS: usize = 64;
pub(crate) const TOKEN_PREFIX: &str = "iuh_";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    /// What the other computer calls itself. Display only.
    pub name: String,
    pub created_at: u64,
    hash: String,
}

pub struct HostGrants {
    file: PathBuf,
    invites: Mutex<HashMap<String, Instant>>,
    /// Serializes read-modify-write of the file.
    write: Mutex<()>,
}

/// Signing key for grants, distinct from the session and device-token keys.
pub fn grant_key(secret: &[u8], password: Option<&str>) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(b"iphone-use host grant v1\0");
    h.update(secret);
    h.update(b"\0");
    h.update(password.unwrap_or("").as_bytes());
    h.finalize().to_vec()
}

fn random(bytes: &mut [u8]) {
    getrandom::fill(bytes).expect("os randomness");
}

/// A printable one-line name of at most 48 characters.
fn clean_name(name: &str) -> String {
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(48).collect();
    if name.is_empty() { "unnamed".into() } else { name }
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl HostGrants {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            file: state_dir.join("host-grants.json"),
            invites: Mutex::default(),
            write: Mutex::default(),
        }
    }

    /// Mint a single-use invite code.
    pub fn invite(&self) -> String {
        let mut bytes = [0u8; 16];
        random(&mut bytes);
        let code = URL_SAFE_NO_PAD.encode(bytes);
        let mut invites = self.invites.lock().unwrap_or_else(|e| e.into_inner());
        invites.retain(|_, issued| issued.elapsed() < INVITE_TTL);
        while invites.len() >= MAX_INVITES {
            let Some(oldest) = invites.iter().min_by_key(|(_, t)| **t).map(|(c, _)| c.clone()) else { break };
            invites.remove(&oldest);
        }
        invites.insert(code.clone(), Instant::now());
        code
    }

    /// Spend `code`: `None` when it is unknown, used or expired, else the new
    /// grant and its token, which is shown this once.
    pub fn redeem(&self, code: &str, name: &str, key: &[u8], now: u64) -> Option<std::io::Result<(Grant, String)>> {
        let issued = self.invites.lock().unwrap_or_else(|e| e.into_inner()).remove(code)?;
        if issued.elapsed() >= INVITE_TTL {
            return None;
        }
        Some(self.add(name, key, now))
    }

    fn add(&self, name: &str, key: &[u8], now: u64) -> std::io::Result<(Grant, String)> {
        let _write = self.write.lock().unwrap_or_else(|e| e.into_inner());
        let mut grants = self.read()?;
        if grants.len() >= MAX_GRANTS {
            return Err(std::io::Error::other("too many computers have access; revoke one first"));
        }
        let (mut id, mut token) = ([0u8; 6], [0u8; 32]);
        random(&mut id);
        random(&mut token);
        let id = hex::encode(id);
        let token = format!("{TOKEN_PREFIX}{id}_{}", URL_SAFE_NO_PAD.encode(token));
        let grant = Grant { id, name: clean_name(name), created_at: now, hash: core::auth::sign(key, &token) };
        grants.push(grant.clone());
        self.save(&grants)?;
        Ok((grant, token))
    }

    /// The grant `token` belongs to. Reads the file each time, so a revocation
    /// holds from the next request on; an unreadable file grants nothing.
    pub fn check(&self, token: &[u8], key: &[u8]) -> Option<Grant> {
        let token = std::str::from_utf8(token).ok().filter(|t| t.len() <= 128)?;
        let (id, _) = token.strip_prefix(TOKEN_PREFIX)?.split_once('_')?;
        let grant = self.read().ok()?.into_iter().find(|grant| grant.id == id)?;
        same(&core::auth::sign(key, token), &grant.hash).then_some(grant)
    }

    pub fn list(&self) -> std::io::Result<Vec<Grant>> {
        self.read()
    }

    /// Whether a grant with this id existed.
    pub fn revoke(&self, id: &str) -> std::io::Result<bool> {
        let _write = self.write.lock().unwrap_or_else(|e| e.into_inner());
        let mut grants = self.read()?;
        let before = grants.len();
        grants.retain(|grant| grant.id != id);
        if grants.len() == before {
            return Ok(false);
        }
        self.save(&grants)?;
        Ok(true)
    }

    fn read(&self) -> std::io::Result<Vec<Grant>> {
        match std::fs::read(&self.file) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    fn save(&self, grants: &[Grant]) -> std::io::Result<()> {
        let dir = self.file.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        // Created 0600, then renamed over the old file.
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&serde_json::to_vec_pretty(grants)?)?;
        file.as_file().sync_all()?;
        file.persist(&self.file).map_err(|error| error.error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_works_once_and_a_grant_until_it_is_revoked() {
        let dir = tempfile::tempdir().unwrap();
        let grants = HostGrants::new(dir.path());
        let key = grant_key(b"secret", Some("pw"));
        let code = grants.invite();
        let (grant, token) = grants.redeem(&code, " Mini\n", &key, 7).unwrap().unwrap();
        assert_eq!(grant.name, "Mini");
        assert!(grants.redeem(&code, "again", &key, 7).is_none());
        assert_eq!(grants.check(token.as_bytes(), &key).unwrap().id, grant.id);
        assert!(grants.check(format!("{token}x").as_bytes(), &key).is_none());
        // A new password ends it.
        assert!(grants.check(token.as_bytes(), &grant_key(b"secret", Some("new"))).is_none());
        // A restarted daemon still knows it, and the file holds no token.
        let restarted = HostGrants::new(dir.path());
        assert!(restarted.check(token.as_bytes(), &key).is_some());
        let path = dir.path().join("host-grants.json");
        assert!(!std::fs::read_to_string(&path).unwrap().contains(&token));
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(restarted.revoke(&grant.id).unwrap());
        assert!(!restarted.revoke(&grant.id).unwrap());
        assert!(grants.check(token.as_bytes(), &key).is_none());
    }

    #[test]
    fn a_damaged_file_grants_nothing_and_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let grants = HostGrants::new(dir.path());
        let key = grant_key(b"secret", None);
        std::fs::write(dir.path().join("host-grants.json"), "{").unwrap();
        assert!(grants.check(b"iuh_00_x", &key).is_none());
        assert!(grants.redeem(&grants.invite(), "x", &key, 1).unwrap().is_err());
        assert_eq!(std::fs::read_to_string(dir.path().join("host-grants.json")).unwrap(), "{");
    }
}
