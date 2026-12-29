//! Phones on other computers: `~/.iphone-use/hosts.json` maps `<host>/<instance>`
//! (`macmini/i13`) to a daemon elsewhere, its addresses and this computer's
//! own credential for it. `iphone-use hosts add` writes it from an invite.
//!
//! A daemon has several addresses (LAN, tailnet, tunnel, relay). [`reach`]
//! asks them all and takes the first that proves it is the paired daemon,
//! before any credential is sent there.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, ensure, Context as _, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client::DaemonClient;
use crate::instances::valid_name;

const INVITE_PREFIX: &str = "iuhosts1_";
/// A tunnel or relay on a slow link still answers within this.
const REACH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FILE: u64 = 262_144;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hosts {
    #[serde(default)]
    pub hosts: Vec<Host>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Host {
    pub label: String,
    /// What that computer calls itself. Two can share a name; `id` cannot.
    #[serde(default)]
    pub computer: String,
    /// That computer's [`computer_id`]; empty for one added by address.
    #[serde(default)]
    pub id: String,
    pub phones: Vec<Phone>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Phone {
    pub instance: String,
    pub urls: Vec<String>,
    pub token: String,
    /// The daemon's probe key (base64url). Absent for one added by address
    /// and token, which then only has its address to identify it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl std::fmt::Debug for Phone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Phone").field("instance", &self.instance).field("urls", &self.urls).finish_non_exhaustive()
    }
}

/// One daemon's part of an invite.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvitePhone {
    #[serde(rename = "i")]
    pub instance: String,
    #[serde(rename = "c")]
    pub code: String,
    #[serde(rename = "k")]
    pub key: String,
    #[serde(rename = "u")]
    pub urls: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    #[serde(rename = "h")]
    pub computer: String,
    #[serde(rename = "m")]
    pub id: String,
    #[serde(rename = "p")]
    pub phones: Vec<InvitePhone>,
}

impl Invite {
    pub fn encode(&self) -> String {
        format!("{INVITE_PREFIX}{}", URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).expect("plain data")))
    }

    pub fn decode(text: &str) -> Result<Self> {
        let body = text.trim().strip_prefix(INVITE_PREFIX)
            .context("not an invite: paste the whole text `iphone-use hosts invite` printed on the other computer")?;
        let bytes = URL_SAFE_NO_PAD.decode(body).context("the invite is damaged or cut short")?;
        let invite: Self = serde_json::from_slice(&bytes).context("the invite is damaged or cut short")?;
        ensure!(!invite.phones.is_empty() && !invite.id.is_empty(), "the invite names no phone or no computer");
        for phone in &invite.phones {
            ensure!(valid_name(&phone.instance), "the invite holds an invalid phone name");
            check_urls(&phone.urls)?;
        }
        Ok(invite)
    }
}

fn check_urls(urls: &[String]) -> Result<()> {
    ensure!(!urls.is_empty() && urls.len() <= 32, "no usable address");
    for url in urls {
        let parsed = reqwest::Url::parse(url).with_context(|| format!("invalid address {url}"))?;
        ensure!(matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()
            && parsed.username().is_empty() && parsed.password().is_none()
            && parsed.query().is_none() && parsed.fragment().is_none(),
            "an address must be a plain http(s) URL");
    }
    Ok(())
}

/// A host label from a computer's name: "Leo's Mac mini" becomes "leo-s-mac-mini".
pub fn label_from(name: &str) -> String {
    let mut label = String::new();
    for c in name.trim_end_matches(".local").chars() {
        if c.is_ascii_alphanumeric() { label.push(c.to_ascii_lowercase()); }
        else if !label.is_empty() && !label.ends_with('-') { label.push('-'); }
    }
    label.truncate(32);
    let label = label.trim_matches('-').to_string();
    if valid_name(&label) { label } else {
        let label: String = format!("mac-{label}").chars().take(32).collect();
        label.trim_matches('-').to_string()
    }
}

/// This computer's name, as the other side lists it and as the phone's owner
/// name shows it.
pub fn computer_name() -> String {
    let mut name = [0u8; 256];
    // SAFETY: gethostname writes at most the supplied buffer length.
    if unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len()) } != 0 { return "computer".into(); }
    let end = name.iter().position(|byte| *byte == 0).unwrap_or(name.len());
    let name = String::from_utf8_lossy(&name[..end]).into_owned();
    match name.split('.').next().unwrap_or("").trim() { "" => "computer".into(), name => name.to_string() }
}

/// An id that stays with this Mac and differs from every other one's, even one
/// with the same name. A hash, so an invite does not carry the hardware UUID.
#[cfg(target_os = "macos")]
pub fn computer_id() -> Result<String> {
    let mut uuid = [0u8; 16];
    let wait = libc::timespec { tv_sec: 5, tv_nsec: 0 };
    // SAFETY: gethostuuid writes 16 bytes and only reads `wait`.
    ensure!(unsafe { libc::gethostuuid(uuid.as_mut_ptr(), &wait) } == 0, "cannot read this Mac's id");
    Ok(iu_core::auth::sign(&uuid, "iphone-use computer id v1").chars().take(22).collect())
}

#[cfg(not(target_os = "macos"))]
pub fn computer_id() -> Result<String> {
    bail!("this system has no computer id")
}

/// `macmini/i13` → (`macmini`, `i13`). `None` for a name on this computer.
pub fn split_name(name: &str) -> Option<(&str, &str)> {
    name.split_once('/').filter(|(host, phone)| valid_name(host) && valid_name(phone))
}

pub fn store_path() -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".iphone-use/hosts.json"))
}

pub fn load(path: &Path) -> Result<Hosts> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let mut file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Hosts::default()),
        Err(error) => return Err(error).with_context(|| format!("cannot open {}", path.display())),
    };
    let metadata = file.metadata()?;
    ensure!(metadata.is_file() && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o077 == 0 && metadata.len() <= MAX_FILE,
        "{} must be a private regular file owned by you (chmod 600)", path.display());
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    // Not the parser's own message: it can quote the file, which holds tokens.
    serde_json::from_str(&text).map_err(|_| anyhow::anyhow!("{} is damaged", path.display()))
}

/// Held from `load` to `save`, so two commands do not undo each other.
pub fn lock(path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::create_dir_all(path.parent().context("no directory")?)?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW).open(path.with_extension("lock"))?;
    file.lock()?;
    Ok(file)
}

pub fn save(path: &Path, hosts: &Hosts) -> Result<()> {
    let dir = path.parent().context("no directory")?;
    std::fs::create_dir_all(dir)?;
    // Created 0600, then renamed over the old file.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&serde_json::to_vec_pretty(hosts)?)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

impl Hosts {
    pub fn phone(&self, name: &str) -> Option<&Phone> {
        let (label, instance) = split_name(name)?;
        self.hosts.iter().find(|host| host.label == label)?.phones.iter().find(|phone| phone.instance == instance)
    }

    /// Every phone as (`host/instance`, phone).
    pub fn phones(&self) -> impl Iterator<Item = (String, &Phone)> {
        self.hosts.iter().flat_map(|host| host.phones.iter()
            .map(move |phone| (format!("{}/{}", host.label, phone.instance), phone)))
    }

    /// Add `phone` under `label`; returns the entry it replaces.
    pub fn put(&mut self, label: &str, computer: &str, id: &str, phone: Phone) -> Result<Option<Phone>> {
        ensure!(valid_name(label), "a host label is lowercase letters, digits and '-', starting with a letter");
        let index = match self.hosts.iter().position(|host| host.label == label) {
            Some(index) => {
                self.check_label(label, id)?;
                index
            }
            None => {
                self.hosts.push(Host { label: label.into(), computer: computer.into(), id: id.into(), phones: Vec::new() });
                self.hosts.len() - 1
            }
        };
        let phones = &mut self.hosts[index].phones;
        let old = phones.iter().position(|old| old.instance == phone.instance).map(|at| phones.remove(at));
        phones.push(phone);
        phones.sort_by(|a, b| a.instance.cmp(&b.instance));
        Ok(old)
    }

    /// Refuse a label another computer already has: its names must never
    /// start to mean a different phone.
    pub fn check_label(&self, label: &str, id: &str) -> Result<()> {
        if let Some(host) = self.hosts.iter().find(|host| host.label == label && host.id != id) {
            bail!("{label} is already in use for another computer ({}); choose a different label with --as, or run iphone-use hosts remove {label} first", host.computer);
        }
        Ok(())
    }
}

/// What a 401 from another computer's daemon means.
pub const ACCESS_ENDED: &str = "that computer ended this one's access, or its password changed; run iphone-use hosts invite there and add it again";

/// Why no address of a phone could be used.
#[derive(Debug, PartialEq, Eq)]
pub enum Unreachable {
    /// Nothing answered.
    Offline,
    /// A daemon answered, but not with the paired one's proof.
    NotPaired,
}

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Offline => "no saved address answers; check that the other computer is awake and iphone-use runs on it, and that this network reaches it",
            Self::NotPaired => "a daemon answers, but it is not the one that was added or its password changed; run iphone-use hosts invite there and add it again",
        })
    }
}

impl std::error::Error for Unreachable {}

fn http(url: &str) -> Result<reqwest::Client> {
    let builder = reqwest::Client::builder()
        .connect_timeout(REACH_TIMEOUT)
        .timeout(REACH_TIMEOUT)
        // A credential must not follow a redirect to another place.
        .redirect(reqwest::redirect::Policy::none());
    // LAN and tailnet addresses are not reachable through a web proxy.
    Ok(if url.starts_with("http://") { builder.no_proxy() } else { builder }.build()?)
}

async fn probe(url: &str, key: Option<&str>) -> Result<(), Unreachable> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| Unreachable::Offline)?;
    let nonce = hex::encode(nonce);
    let offline = |_| Unreachable::Offline;
    let answer: Value = http(url).map_err(|_| Unreachable::Offline)?
        .get(format!("{url}/pair/probe?n={nonce}")).send().await.map_err(offline)?
        .json().await.map_err(offline)?;
    let proof = answer["proof"].as_str().ok_or(Unreachable::Offline)?;
    let Some(key) = key else { return Ok(()) };
    let key = URL_SAFE_NO_PAD.decode(key).map_err(|_| Unreachable::NotPaired)?;
    let expected = iu_core::auth::sign(&key, &nonce);
    let same = proof.len() == expected.len()
        && proof.bytes().zip(expected.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0;
    if same { Ok(()) } else { Err(Unreachable::NotPaired) }
}

/// How long an earlier address may still answer after a later one has.
const EARLIER_GRACE: Duration = Duration::from_millis(300);

/// The address to use now: of those that prove themselves, the earliest in
/// `urls`, which lists the LAN first and the relay last. All are asked at
/// once, so an address that is not reachable from here costs only the grace.
pub async fn reach(urls: &[String], key: Option<&str>) -> Result<String, Unreachable> {
    let mut probes = tokio::task::JoinSet::new();
    for (index, url) in urls.iter().enumerate() {
        let (url, key) = (url.trim_end_matches('/').to_string(), key.map(str::to_string));
        probes.spawn(async move { (index, probe(&url, key.as_deref()).await.map(|()| url)) });
    }
    let mut why = Unreachable::Offline;
    let mut waiting = vec![true; urls.len()];
    let mut best: Option<(usize, String)> = None;
    let mut until = None;
    loop {
        if let Some((index, url)) = &best {
            if !waiting[..*index].contains(&true) { return Ok(url.clone()); }
        }
        let next = match until {
            Some(until) => tokio::time::timeout_at(until, probes.join_next()).await.unwrap_or(None),
            None => probes.join_next().await,
        };
        let Some(done) = next else { return best.map(|(_, url)| url).ok_or(why) };
        let Ok((index, answer)) = done else { continue };
        waiting[index] = false;
        match answer {
            Ok(url) if best.as_ref().is_none_or(|(known, _)| index < *known) => {
                best = Some((index, url));
                until.get_or_insert_with(|| tokio::time::Instant::now() + EARLIER_GRACE);
            }
            Err(Unreachable::NotPaired) => why = Unreachable::NotPaired,
            _ => {}
        }
    }
}

/// The owner name a session here uses on another computer's phone. Two
/// computers can both run an `mcp-123`; the name keeps their leases apart, and
/// the other daemon never takes the pid for one of its own processes.
pub fn remote_owner(owner: &str) -> String {
    // Without an id, one name per process: never one shared with another Mac.
    let id = computer_id().unwrap_or_else(|_| format!("p{}", std::process::id()));
    owner_on(owner, &computer_name(), &id)
}

fn owner_on(owner: &str, computer: &str, id: &str) -> String {
    let computer: String = computer.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(20).collect();
    let computer = format!("{computer}-{}", id.chars().take(10).collect::<String>());
    let mut name = format!("{owner}@{computer}");
    if iu_core::owner_process::owner_pid(&name).is_some() || !name.is_ascii() || name.len() > 64 {
        // Still one name per owner: two sessions must not share a lease.
        let hash = hex::encode(iu_core::auth::sign(b"iphone-use owner", owner));
        name = format!("remote-{}@{computer}", &hash[..16]);
    }
    name
}

/// A client for `phone` at the address that answers now.
pub async fn connect(phone: &Phone, owner: &str) -> Result<DaemonClient, Unreachable> {
    let url = reach(&phone.urls, phone.key.as_deref()).await?;
    Ok(DaemonClient::new(url, Some(phone.token.clone())).with_owner(remote_owner(owner)).for_remote_phone())
}

/// Trade one part of an invite for this computer's own credential.
pub async fn redeem(invited: &InvitePhone) -> Result<Phone> {
    let url = reach(&invited.urls, Some(&invited.key)).await?;
    let response = http(&url)?.post(format!("{url}/pair/host"))
        .json(&serde_json::json!({"code": invited.code, "name": computer_name()}))
        .send().await.map_err(|error| error.without_url())?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    let Some(token) = body["token"].as_str().filter(|_| status.is_success()) else {
        bail!("{}", body["hint"].as_str().map(str::to_string).unwrap_or_else(|| format!("the other computer refused (HTTP {status})")));
    };
    Ok(Phone {
        instance: invited.instance.clone(),
        urls: invited.urls.iter().map(|url| url.trim_end_matches('/').to_string()).collect(),
        token: token.to_string(),
        key: Some(invited.key.clone()),
    })
}

/// Ask the other computer to forget this one's credential.
pub async fn give_up(phone: &Phone) -> Result<()> {
    let url = reach(&phone.urls, phone.key.as_deref()).await?;
    let response = http(&url)?.post(format!("{url}/agent/host-grants/revoke"))
        .bearer_auth(&phone.token).header("X-Phone-Control", "1")
        .json(&serde_json::json!({"self": true}))
        .send().await.map_err(|error| error.without_url())?;
    // 401: it was revoked there already.
    ensure!(response.status().is_success() || response.status() == 401, "HTTP {}", response.status());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone(instance: &str, token: &str) -> Phone {
        Phone { instance: instance.into(), urls: vec!["http://10.0.0.2:44321".into()], token: token.into(), key: None }
    }

    #[test]
    fn names_are_host_slash_instance_and_nothing_else() {
        assert_eq!(split_name("macmini/i13"), Some(("macmini", "i13")));
        assert_eq!(split_name("macmini/default"), Some(("macmini", "default")));
        for bad in ["i13", "../i13", "a/../b", "/i13", "macmini/", "Mac/i13", "a/b/c"] {
            assert_eq!(split_name(bad), None, "{bad}");
        }
        assert_eq!(label_from("Leos-Mac-mini.local"), "leos-mac-mini");
        assert_eq!(label_from("192"), "mac-192");
        assert!(valid_name(&label_from("电脑")));
    }

    #[test]
    fn an_invite_survives_the_clipboard_and_a_cut_one_is_refused() {
        let invite = Invite { computer: "mini".into(), id: "id".into(), phones: vec![InvitePhone {
            instance: "i13".into(), code: "c".into(), key: "a2V5".into(), urls: vec!["https://x.ts.net/ix".into()] }] };
        let text = invite.encode();
        assert_eq!(Invite::decode(&format!("  {text}\n")).unwrap(), invite);
        assert!(Invite::decode(&text[..text.len() - 5]).is_err());
        assert!(Invite::decode("http://x/pair?c=1").is_err());
        let mut bad = invite;
        bad.phones[0].urls = vec!["https://user@x/".into()];
        assert!(Invite::decode(&bad.encode()).is_err());
    }

    #[test]
    fn the_store_is_private_and_a_label_stays_one_computer() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".iphone-use/hosts.json");
        let mut hosts = load(&path).unwrap();
        assert!(hosts.put("mini", "Mini", "a", phone("i13", "one")).unwrap().is_none());
        assert_eq!(hosts.put("mini", "Mini", "a", phone("i13", "two")).unwrap().unwrap().token, "one");
        // Another Mac of the same name, and one added by address.
        for id in ["b", ""] { assert!(hosts.put("mini", "Mini", id, phone("i13", "x")).is_err()); }
        save(&path, &hosts).unwrap();
        assert_eq!(load(&path).unwrap(), hosts);
        assert_eq!(hosts.phone("mini/i13").unwrap().token, "two");
        assert!(hosts.phone("mini/ix").is_none());
        assert!(!format!("{hosts:?}").contains("two"), "a token must not reach a log");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&path).is_err());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_computer_keeps_its_id() {
        assert_eq!(computer_id().unwrap(), computer_id().unwrap());
        assert_eq!(computer_id().unwrap().len(), 22);
    }

    /// A daemon that proves nothing and answers after `delay` ms.
    async fn answers_after(delay: u64) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = stream.read(&mut [0u8; 2048]).await;
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    let body = r#"{"proof":"x"}"#;
                    let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                });
            }
        });
        url
    }

    #[tokio::test]
    async fn the_lan_is_taken_over_a_relay_that_answers_a_little_sooner() {
        let (lan, relay, never) = (answers_after(80).await, answers_after(0).await, answers_after(60_000).await);
        assert_eq!(reach(&[lan.clone(), relay.clone()], None).await.unwrap(), lan);
        let started = std::time::Instant::now();
        assert_eq!(reach(&[never, relay.clone()], None).await.unwrap(), relay);
        assert!(started.elapsed() < Duration::from_secs(4), "an address that never answers costs only the grace");
        assert_eq!(reach(&["http://127.0.0.1:1".into(), relay.clone()], None).await.unwrap(), relay);
        assert_eq!(reach(&["http://127.0.0.1:1".into()], None).await, Err(Unreachable::Offline));
    }

    #[test]
    fn long_owners_stay_apart_after_shortening() {
        let long = "a".repeat(60);
        let (one, two) = (remote_owner(&format!("{long}-1")), remote_owner(&format!("{long}-2")));
        assert!(one != two && one.len() <= 64, "{one} {two}");
        for owner in ["claude", &long] {
            assert_ne!(owner_on(owner, "MacBook-Pro", "aaaa"), owner_on(owner, "MacBook-Pro", "bbbb"), "two Macs of one name");
        }
        assert_eq!(one, remote_owner(&format!("{long}-1")), "a shared owner is one name in every process");
    }

    #[test]
    fn a_remote_owner_is_never_a_local_pid() {
        for owner in ["mcp-123", "mcp-123-4", "手机", "nightly"] {
            let name = remote_owner(owner);
            assert!(iu_core::owner_process::owner_pid(&name).is_none(), "{name}");
            assert!(name.is_ascii() && name.len() <= 64, "{name}");
        }
    }
}
