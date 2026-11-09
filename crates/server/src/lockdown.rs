//! Device facts straight from the iPhone's lockdownd (TCP 62078 through
//! macOS's usbmuxd), so setup does not spawn `xcrun devicectl` for them.
//!
//! `devicectl` answers in 0.2–0.3 s over USB but goes through CoreDevice,
//! which over Wi-Fi took over a minute on one phone. Lockdown over usbmuxd is
//! a local socket: the plain (session-less) values come back in ~20 ms, and
//! the developer-disk-image state in ~0.15 s including a TLS session.
//!
//! - [`device_info`]: name, iOS version, model, build. Session-less GetValue,
//!   which lockdownd answers for these keys without pairing.
//! - [`ddi_status`]: whether the Developer Disk Image is mounted, from the
//!   `com.apple.mobile.mobile_image_mounter` service (needs a paired session).
//! - [`passcode_protected`]: `PasswordProtected`, which lockdownd only
//!   answers inside a paired session.
//! - [`open_service`]: a connected stream to any lockdown service (syslog
//!   relay, crash reports, location simulation), for the modules that speak
//!   that service's protocol.
//!
//! `PasswordProtected` is not "a passcode is set": on a 12 mini (iOS 15.4.1)
//! with a passcode it read `true` while the phone was locked and `false` while
//! it was unlocked. Only a `false` read on a locked phone means there is no
//! passcode (see `crate::lock_readiness::merge_passcode`). Nor does it tell
//! the lock state itself; setup keeps `devicectl device info lockState` for
//! that. No lockdown domain carries the Auto-Lock setting; the device runner
//! reads that one (see `crate::lock_readiness`).
//!
//! Framing: a 4-byte big-endian length, then an XML property list. The TLS
//! session pins the device certificate from the pairing record and presents
//! the host certificate, the same identity Xcode and Finder use.

use crate::usbmux::{self, Value};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const LOCKDOWN_PORT: u16 = 62078;
const IMAGE_MOUNTER: &str = "com.apple.mobile.mobile_image_mounter";
const LABEL: &str = "iphone-use";
/// One request/reply exchange; lockdownd answers in milliseconds.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_MESSAGE: usize = 4 << 20;
/// Where iOS 17+ mounts the personalized developer image.
const DEVELOPER_MOUNT_PATH: &str = "/System/Developer";

/// The phone is not attached to usbmuxd at all (unplugged, or a Wi-Fi-only
/// CoreDevice connection). Callers fall back to `devicectl` on this error.
#[derive(Debug)]
pub struct NotAttached(pub String);

impl std::fmt::Display for NotAttached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "iPhone {} is not attached to usbmuxd", self.0)
    }
}

impl std::error::Error for NotAttached {}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DeviceInfo {
    pub udid: String,
    pub name: Option<String>,
    pub product_version: Option<String>,
    pub product_type: Option<String>,
    pub build_version: Option<String>,
    /// The Wi-Fi MAC address (`WiFiAddress`); finds the phone over Bonjour.
    pub wifi_address: Option<String>,
    /// `usb` or `network`, as usbmuxd lists the attachment.
    pub connection: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DdiStatus {
    pub udid: String,
    pub mounted: bool,
    /// `Personalized` (iOS 17+) or `Developer` (older iOS), when mounted.
    pub image_type: Option<String>,
    pub image_version: Option<String>,
    pub connection: &'static str,
}

/// Name, iOS version, model and build, without a lockdown session.
pub async fn device_info(udid: &str) -> Result<DeviceInfo> {
    let attached = attached(udid).await?;
    let mut stream = usbmux::connect(attached.device_id, LOCKDOWN_PORT)
        .await
        .context("connect to lockdownd")?;
    let mut values = Vec::new();
    for key in [
        "DeviceName",
        "ProductVersion",
        "ProductType",
        "BuildVersion",
        "WiFiAddress",
    ] {
        let body = request(&[("Label", LABEL), ("Request", "GetValue"), ("Key", key)]);
        let reply = exchange(&mut stream, &body).await?;
        values.push((
            key,
            reply
                .get("Value")
                .and_then(Value::as_str)
                .map(str::to_string),
        ));
    }
    let take = |key: &str| {
        values
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.clone())
    };
    Ok(DeviceInfo {
        udid: attached.serial.clone(),
        name: take("DeviceName"),
        product_version: take("ProductVersion"),
        product_type: take("ProductType"),
        build_version: take("BuildVersion"),
        wifi_address: take("WiFiAddress"),
        connection: connection(&attached),
    })
}

/// Whether the Developer Disk Image is mounted, through a paired session.
pub async fn ddi_status(udid: &str) -> Result<DdiStatus> {
    let attached = attached(udid).await?;
    let pair = PairRecord::parse(&usbmux::read_pair_record(&attached.serial).await?)?;
    let tls = Arc::new(pair.tls_config()?);
    let service = start_paired_service(&attached, &pair, &tls, IMAGE_MOUNTER).await?;

    let raw = usbmux::connect(attached.device_id, service.port)
        .await
        .context("connect to the image mounter")?;
    let (mounted, image_type, image_version) = if service.ssl {
        let mut stream = handshake(&tls, raw).await.context("image mounter TLS")?;
        query_mounted(&mut stream).await?
    } else {
        let mut stream = raw;
        query_mounted(&mut stream).await?
    };
    Ok(DdiStatus {
        udid: attached.serial.clone(),
        mounted,
        image_type,
        image_version,
        connection: connection(&attached),
    })
}

/// Whether lockdownd starts the developer service `name` (for example
/// `com.apple.testmanagerd.lockdown.secure`) through a paired session. A mounted
/// Developer Disk Image that does not match the iOS (or a stale one left
/// mounted) still reads as mounted, but every developer service then fails
/// with `InvalidService`; this is the check that tells.
pub async fn start_developer_service(udid: &str, name: &str) -> Result<()> {
    let attached = attached(udid).await?;
    let pair = PairRecord::parse(&usbmux::read_pair_record(&attached.serial).await?)?;
    let tls = Arc::new(pair.tls_config()?);
    start_paired_service(&attached, &pair, &tls, name).await?;
    Ok(())
}

/// A byte stream to a lockdown service, plain or TLS as the service asks.
pub trait ServiceIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> ServiceIo for T {}

/// The connected stream [`open_service`] returns.
pub type ServiceStream = Box<dyn ServiceIo>;

/// Start the lockdown service `name` (for example `com.apple.syslog_relay`)
/// through a paired session and connect to it over usbmuxd, wrapped in TLS
/// when lockdownd answers `EnableServiceSSL`. What the stream carries is the
/// service's own protocol; the lockdown session is closed by then.
pub async fn open_service(udid: &str, name: &str) -> Result<ServiceStream> {
    let attached = attached(udid).await?;
    open_attached_service(&attached, name).await
}

/// Open only the selected XCTest Runner's shared Documents over its current
/// USB attachment. There is no network fallback or whole-container vending.
/// Callers still enforce their owner/privacy scope around reads/publication.
pub async fn open_runner_documents(
    udid: &str,
    bundle: &str,
) -> Result<crate::afc::AfcClient<ServiceStream>> {
    validate_runner_documents_bundle(bundle)?;
    let attached = attached(udid).await?;
    if !attached.usb {
        bail!("Runner Documents requires a wired USB attachment");
    }
    let mut stream = open_attached_service(&attached, "com.apple.mobile.house_arrest").await?;
    vend_runner_documents(&mut stream, bundle).await?;
    Ok(crate::afc::AfcClient::new(stream))
}

fn validate_runner_documents_bundle(bundle: &str) -> Result<()> {
    if !crate::app_lookup::valid_bundle(bundle) || !bundle.ends_with(".xctrunner") {
        bail!("Documents access requires an exact XCTest Runner bundle identifier");
    }
    Ok(())
}

async fn vend_runner_documents<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    bundle: &str,
) -> Result<()> {
    validate_runner_documents_bundle(bundle)?;
    let reply = exchange(
        stream,
        &request(&[("Command", "VendDocuments"), ("Identifier", bundle)]),
    )
    .await?;
    if reply.get("Error").is_some()
        || reply.get("Status").and_then(Value::as_str) != Some("Complete")
    {
        bail!("Runner Documents vending was refused or not confirmed");
    }
    Ok(())
}

async fn open_attached_service(attached: &usbmux::Attached, name: &str) -> Result<ServiceStream> {
    let pair = PairRecord::parse(&usbmux::read_pair_record(&attached.serial).await?)?;
    let tls = Arc::new(pair.tls_config()?);
    let service = start_paired_service(attached, &pair, &tls, name).await?;
    let raw = usbmux::connect(attached.device_id, service.port)
        .await
        .with_context(|| format!("connect to {name}"))?;
    Ok(if service.ssl {
        Box::new(
            handshake(&tls, raw)
                .await
                .with_context(|| format!("{name} TLS"))?,
        )
    } else {
        Box::new(raw)
    })
}

/// `PasswordProtected`: a passcode is required right now (see the module
/// notes: `false` on an unlocked phone proves nothing). lockdownd refuses
/// this key without a session (`GetProhibited`), so this pairs the same way
/// [`ddi_status`] does; over USB or a Wi-Fi attachment alike.
pub async fn passcode_protected(udid: &str) -> Result<bool> {
    let reply = session_value(udid, None, "PasswordProtected").await?;
    reply
        .get("Value")
        .and_then(Value::as_bool)
        .context("PasswordProtected had no boolean value")
}

/// The phone's Bluetooth address (`aa:bb:cc:dd:ee:ff`), which a Bluetooth
/// HID bridge pairs with (see `crate::hid`).
pub async fn bluetooth_address(udid: &str) -> Result<String> {
    let reply = session_value(udid, None, "BluetoothAddress").await?;
    reply
        .get("Value")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .context("BluetoothAddress had no string value")
}

/// The phone's region setting (`com.apple.international` `Locale`, such as
/// `ja_JP` or `zh_CN`) as a lowercase two-letter code: `jp`, `cn`. `None`
/// when the locale names no region.
pub async fn device_region(udid: &str) -> Result<Option<String>> {
    let reply = session_value(udid, Some("com.apple.international"), "Locale").await?;
    Ok(reply
        .get("Value")
        .and_then(Value::as_str)
        .and_then(region_of_locale))
}

/// `ja_JP` / `zh-Hans_CN` / `en_US@calendar=gregorian` → `jp` / `cn` / `us`.
pub fn region_of_locale(locale: &str) -> Option<String> {
    let locale = locale.split('@').next().unwrap_or(locale);
    let region = locale.rsplit(['_', '-']).next()?;
    (region.len() == 2 && region.chars().all(|c| c.is_ascii_alphabetic()) && region != locale)
        .then(|| region.to_ascii_lowercase())
}

/// The App Store storefront the phone's apps were bought from
/// (`storefrontCountryCode` in each app's `iTunesMetadata`, from
/// `com.apple.mobile.installation_proxy`): the Apple ID's store, which the
/// Region setting is not — a phone in Japan read `zh-Hans_US` there while its
/// apps said `jp`. The most common code among `bundles` wins; `None` when
/// none of them came from the App Store.
pub async fn app_store_country(udid: &str, bundles: &[String]) -> Result<Option<String>> {
    if bundles.is_empty() {
        return Ok(None);
    }
    let mut ids = String::new();
    for bundle in bundles {
        ids.push_str(&format!("<string>{}</string>", usbmux::escape(bundle)));
    }
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict><key>Label</key><string>{LABEL}</string>\
         <key>Command</key><string>Lookup</string><key>ClientOptions</key><dict>\
         <key>BundleIDs</key><array>{ids}</array>\
         <key>ReturnAttributes</key><array><string>CFBundleIdentifier</string>\
         <string>iTunesMetadata</string></array></dict></dict></plist>\n"
    );
    let mut stream = open_service(udid, "com.apple.mobile.installation_proxy").await?;
    let mut counts: Vec<(String, usize)> = Vec::new();
    tokio::time::timeout(EXCHANGE_TIMEOUT, async {
        stream.write_all(&frame(&body)).await?;
        stream.flush().await?;
        // Lookup answers in one message; a few more are tolerated until `Complete`.
        for _ in 0..8 {
            let mut header = [0u8; 4];
            stream.read_exact(&mut header).await?;
            let length = u32::from_be_bytes(header) as usize;
            if length == 0 || length > MAX_MESSAGE {
                bail!("installation_proxy reply length {length} is out of range");
            }
            let mut payload = vec![0u8; length];
            stream.read_exact(&mut payload).await?;
            let reply = plist::Value::from_reader(std::io::Cursor::new(payload))
                .context("installation_proxy reply is not a property list")?;
            let reply = reply.as_dictionary().context("installation_proxy reply is not a dictionary")?;
            if let Some(error) = reply.get("Error").and_then(plist::Value::as_string) {
                bail!("installation_proxy Lookup failed: {error}");
            }
            let found = reply.get("LookupResult").and_then(plist::Value::as_dictionary);
            for app in found.into_iter().flat_map(|apps| apps.values()) {
                let code = app
                    .as_dictionary()
                    .and_then(|app| app.get("iTunesMetadata"))
                    .and_then(plist::Value::as_data)
                    .and_then(|data| plist::Value::from_reader(std::io::Cursor::new(data)).ok())
                    .and_then(|meta| {
                        meta.as_dictionary()?
                            .get("storefrontCountryCode")?
                            .as_string()
                            .map(str::to_ascii_lowercase)
                    })
                    .filter(|code| code.len() == 2 && code.chars().all(|c| c.is_ascii_lowercase()));
                if let Some(code) = code {
                    match counts.iter_mut().find(|(seen, _)| *seen == code) {
                        Some((_, count)) => *count += 1,
                        None => counts.push((code, 1)),
                    }
                }
            }
            if reply.get("Status").and_then(plist::Value::as_string) == Some("Complete") {
                break;
            }
        }
        Ok(())
    })
    .await
    .context("installation_proxy did not answer in time")??;
    // Ties keep the first app's store.
    Ok(counts
        .iter()
        .fold(None::<&(String, usize)>, |best, row| match best {
            Some(best) if best.1 >= row.1 => Some(best),
            _ => Some(row),
        })
        .map(|(code, _)| code.clone()))
}

/// One `GetValue` inside a paired lockdown session (keys lockdownd refuses
/// without one, `GetProhibited`), over USB or a Wi-Fi attachment alike.
async fn session_value(udid: &str, domain: Option<&str>, key: &str) -> Result<Value> {
    let attached = attached(udid).await?;
    let pair = PairRecord::parse(&usbmux::read_pair_record(&attached.serial).await?)?;
    let tls = Arc::new(pair.tls_config()?);
    let mut plain = usbmux::connect(attached.device_id, LOCKDOWN_PORT)
        .await
        .context("connect to lockdownd")?;
    let reply = exchange(
        &mut plain,
        &request(&[
            ("Label", LABEL),
            ("Request", "StartSession"),
            ("HostID", &pair.host_id),
            ("SystemBUID", &pair.system_buid),
        ]),
    )
    .await?;
    lockdown_error(&reply, "StartSession")?;
    let mut fields = vec![("Label", LABEL), ("Request", "GetValue"), ("Key", key)];
    if let Some(domain) = domain {
        fields.push(("Domain", domain));
    }
    let get = request(&fields);
    let reply = if reply.get("EnableSessionSSL").and_then(Value::as_bool) == Some(true) {
        let mut session = handshake(&tls, plain)
            .await
            .context("lockdown TLS session")?;
        exchange(&mut session, &get).await?
    } else {
        exchange(&mut plain, &get).await?
    };
    lockdown_error(&reply, &format!("GetValue {key}"))?;
    Ok(reply)
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RunnerStatus {
    pub udid: String,
    pub port: u16,
    /// The runner's per-launch session id: a new runner process answers with
    /// a new one, which is how setup tells it from one still exiting.
    pub session_id: Option<String>,
    pub state: Option<String>,
    pub connection: &'static str,
}

/// `GET /status` on the runner's device port, straight through usbmuxd over
/// USB, or the CoreDevice tunnel of a Wi-Fi phone (`usbmux::connect_port`).
///
/// Setup used to learn that the runner serves from the `ServerURLHere` line
/// xcodebuild copies into its log, but xcodebuild writes that file through a
/// block buffer: on an iPhone 13 the line landed ~4 s after the runner
/// printed it. Asking the port answers within milliseconds of the server
/// starting.
///
/// `auth` signs the request: a runner that requires signing answers an
/// unsigned `/status` with 401.
pub async fn runner_status(
    udid: &str,
    port: u16,
    auth: &crate::runner_token::TokenSource,
) -> Result<RunnerStatus> {
    const STATUS_TIMEOUT: Duration = Duration::from_millis(800);
    let want = usbmux::normalize_udid(udid);
    if want.is_empty() {
        bail!("empty UDID");
    }
    let (mut stream, path) = match usbmux::connect_port(&want, port).await {
        Ok(connected) => connected,
        Err(error) => {
            // Keep `NotAttached` for a phone that is nowhere at all.
            attached(udid).await?;
            return Err(error);
        }
    };
    let serial = match usbmux::find_attached(&want).await {
        Ok(Some(found)) => found.serial,
        _ => udid.to_string(),
    };
    let body = tokio::time::timeout(STATUS_TIMEOUT, async {
        stream
            .write_all(
                format!(
                    "GET /status HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n{}\r\n",
                    crate::runner_token::header_line(auth, "GET", "/status", b"")
                )
                .as_bytes(),
            )
            .await?;
        let mut response = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let read = stream.read(&mut chunk).await?;
            if read == 0 || response.len() > MAX_MESSAGE {
                break;
            }
            response.extend_from_slice(&chunk[..read]);
        }
        anyhow::Ok(response)
    })
    .await
    .context("the runner did not answer /status in time")??;
    let (session_id, state) = parse_runner_status(&body)?;
    Ok(RunnerStatus {
        udid: serial,
        port,
        session_id,
        state,
        connection: path.as_str(),
    })
}

/// The session id and `value.state` from a raw HTTP `/status` response.
fn parse_runner_status(response: &[u8]) -> Result<(Option<String>, Option<String>)> {
    let text = String::from_utf8_lossy(response);
    let status_line = text.lines().next().unwrap_or_default();
    if !status_line.starts_with("HTTP/") || !status_line.contains(" 200") {
        bail!("the runner answered {status_line:?}");
    }
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or_default();
    let json: serde_json::Value =
        serde_json::from_str(body.trim()).context("the runner's /status is not JSON")?;
    let session = json
        .get("sessionId")
        .or_else(|| json.pointer("/value/sessionId"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let state = json
        .pointer("/value/state")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    Ok((session, state))
}

async fn attached(udid: &str) -> Result<usbmux::Attached> {
    let want = usbmux::normalize_udid(udid);
    if want.is_empty() {
        bail!("empty UDID");
    }
    usbmux::find_attached(&want)
        .await?
        .ok_or_else(|| NotAttached(udid.to_string()).into())
}

fn connection(attached: &usbmux::Attached) -> &'static str {
    if attached.usb {
        "usb"
    } else {
        "network"
    }
}

struct Service {
    port: u16,
    ssl: bool,
}

/// `StartSession` with the pairing record (TLS when lockdownd asks for it),
/// then `StartService name` inside that session.
async fn start_paired_service(
    attached: &usbmux::Attached,
    pair: &PairRecord,
    tls: &Arc<rustls::ClientConfig>,
    name: &str,
) -> Result<Service> {
    let mut plain = usbmux::connect(attached.device_id, LOCKDOWN_PORT)
        .await
        .context("connect to lockdownd")?;
    let reply = exchange(
        &mut plain,
        &request(&[
            ("Label", LABEL),
            ("Request", "StartSession"),
            ("HostID", &pair.host_id),
            ("SystemBUID", &pair.system_buid),
        ]),
    )
    .await?;
    lockdown_error(&reply, "StartSession")?;
    if reply.get("EnableSessionSSL").and_then(Value::as_bool) == Some(true) {
        let mut session = handshake(tls, plain)
            .await
            .context("lockdown TLS session")?;
        start_service(&mut session, name).await
    } else {
        start_service(&mut plain, name).await
    }
}

async fn start_service<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    name: &str,
) -> Result<Service> {
    let reply = exchange(
        stream,
        &request(&[
            ("Label", LABEL),
            ("Request", "StartService"),
            ("Service", name),
        ]),
    )
    .await?;
    lockdown_error(&reply, "StartService")?;
    let port = reply
        .get("Port")
        .and_then(Value::as_int)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0)
        .context("StartService reply had no port")?;
    Ok(Service {
        port,
        ssl: reply.get("EnableServiceSSL").and_then(Value::as_bool) == Some(true),
    })
}

/// iOS 17+ lists the mounted personalized image in `CopyDevices`; older iOS
/// answers `LookupImage` for the `Developer` type with its signature.
async fn query_mounted<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
) -> Result<(bool, Option<String>, Option<String>)> {
    let reply = exchange(stream, &request(&[("Command", "CopyDevices")])).await?;
    if let Some(found) = developer_image(&reply) {
        return Ok(found);
    }
    let reply = exchange(
        stream,
        &request(&[("Command", "LookupImage"), ("ImageType", "Developer")]),
    )
    .await?;
    let signed = reply
        .get("ImageSignature")
        .and_then(Value::as_array)
        .is_some_and(|signatures| !signatures.is_empty());
    Ok(if signed {
        (true, Some("Developer".to_string()), None)
    } else {
        (false, None, None)
    })
}

fn developer_image(reply: &Value) -> Option<(bool, Option<String>, Option<String>)> {
    reply
        .get("EntryList")?
        .as_array()?
        .iter()
        .find_map(|entry| {
            let mount_path = entry.get("MountPath").and_then(Value::as_str);
            let personalized = entry.get("PersonalizedImageType").and_then(Value::as_str);
            let disk_type = entry.get("DiskImageType").and_then(Value::as_str);
            let developer = mount_path == Some(DEVELOPER_MOUNT_PATH)
                || personalized == Some("DeveloperDiskImage")
                || disk_type == Some("Developer");
            if !developer || entry.get("IsMounted").and_then(Value::as_bool) == Some(false) {
                return None;
            }
            Some((
                true,
                disk_type.map(str::to_string),
                entry
                    .get("PersonalizedImageVersion")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            ))
        })
}

fn lockdown_error(reply: &Value, what: &str) -> Result<()> {
    if let Some(error) = reply.get("Error").and_then(Value::as_str) {
        match error {
            "InvalidHostID" | "InvalidPairRecord" => {
                bail!("{what}: this Mac's pairing is no longer valid on the iPhone ({error}); trust this Mac again")
            }
            _ => bail!("{what} failed: {error}"),
        }
    }
    Ok(())
}

/// An XML property list with string values, which is all these requests need.
fn request(entries: &[(&str, &str)]) -> String {
    let mut body = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>",
    );
    for (key, value) in entries {
        body.push_str(&format!(
            "<key>{}</key><string>{}</string>",
            usbmux::escape(key),
            usbmux::escape(value)
        ));
    }
    body.push_str("</dict></plist>\n");
    body
}

fn frame(body: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(body.as_bytes());
    out
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, body: &str) -> Result<Value> {
    tokio::time::timeout(EXCHANGE_TIMEOUT, async {
        stream.write_all(&frame(body)).await?;
        stream.flush().await?;
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).await?;
        let length = u32::from_be_bytes(header) as usize;
        if length == 0 || length > MAX_MESSAGE {
            bail!("lockdown reply length {length} is out of range");
        }
        let mut payload = vec![0u8; length];
        stream.read_exact(&mut payload).await?;
        if payload.starts_with(b"bplist") {
            bail!("lockdown answered with a binary property list");
        }
        let text = String::from_utf8(payload).context("lockdown reply is not UTF-8")?;
        usbmux::parse_plist(&text)
    })
    .await
    .context("lockdownd did not answer in time")?
}

// ── Pairing record and TLS ─────────────────────────────────────────────────

struct PairRecord {
    host_id: String,
    system_buid: String,
    host_certificate: Vec<u8>,
    host_private_key: Vec<u8>,
    device_certificate: Vec<u8>,
}

impl std::fmt::Debug for PairRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print key material.
        f.debug_struct("PairRecord").finish_non_exhaustive()
    }
}

impl PairRecord {
    fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.starts_with(b"bplist") {
            bail!(
                "the pairing record is a binary property list, which this reader does not handle"
            );
        }
        let text = std::str::from_utf8(bytes).context("pairing record is not UTF-8")?;
        let record = usbmux::parse_plist(text).context("parse the pairing record")?;
        let string = |key: &str| {
            record
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .with_context(|| format!("pairing record has no {key}"))
        };
        let data = |key: &str| {
            record
                .get(key)
                .and_then(Value::as_data)
                .map(<[u8]>::to_vec)
                .with_context(|| format!("pairing record has no {key}"))
        };
        Ok(Self {
            host_id: string("HostID")?,
            system_buid: string("SystemBUID")?,
            host_certificate: data("HostCertificate")?,
            host_private_key: data("HostPrivateKey")?,
            device_certificate: data("DeviceCertificate")?,
        })
    }

    fn tls_config(&self) -> Result<rustls::ClientConfig> {
        use rustls::pki_types::{
            CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer,
        };
        let (_, host_cert) = pem_to_der(&self.host_certificate).context("host certificate")?;
        let (_, device_cert) =
            pem_to_der(&self.device_certificate).context("device certificate")?;
        let (label, key) = pem_to_der(&self.host_private_key).context("host private key")?;
        let key = match label.as_str() {
            "PRIVATE KEY" => PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
            "RSA PRIVATE KEY" => PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(key)),
            other => bail!("unsupported host private key type {other:?}"),
        };
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = Arc::new(PinnedDevice {
            certificate: device_cert,
            provider: provider.clone(),
        });
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13])
            .context("TLS versions")?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_auth_cert(vec![CertificateDer::from(host_cert)], key)
            .context("host certificate and key")?;
        config.enable_sni = false;
        Ok(config)
    }
}

async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    config: &Arc<rustls::ClientConfig>,
    stream: S,
) -> Result<tokio_rustls::client::TlsStream<S>> {
    // lockdownd has no host name; SNI is off and the verifier pins the
    // certificate, so this name is never checked.
    let name = rustls::pki_types::ServerName::try_from("lockdown")
        .context("server name")?
        .to_owned();
    tokio::time::timeout(
        EXCHANGE_TIMEOUT,
        tokio_rustls::TlsConnector::from(config.clone()).connect(name, stream),
    )
    .await
    .context("TLS handshake timed out")?
    .context("TLS handshake")
}

/// The first PEM block in `pem`: its label and DER bytes.
fn pem_to_der(pem: &[u8]) -> Result<(String, Vec<u8>)> {
    use base64::Engine as _;
    let text = std::str::from_utf8(pem).context("PEM is not UTF-8")?;
    let begin = text.find("-----BEGIN ").context("no PEM header")?;
    let after = &text[begin + "-----BEGIN ".len()..];
    let label_end = after.find("-----").context("malformed PEM header")?;
    let label = after[..label_end].to_string();
    let body_start = &after[label_end + "-----".len()..];
    let end_marker = format!("-----END {label}-----");
    let body_end = body_start.find(&end_marker).context("no PEM footer")?;
    let base64: String = body_start[..body_end]
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(base64.as_bytes())
        .context("PEM body is not base64")?;
    Ok((label, der))
}

/// Accepts exactly the device certificate recorded at pairing time.
#[derive(Debug)]
struct PinnedDevice {
    certificate: Vec<u8>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for PinnedDevice {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if end_entity.as_ref() == self.certificate.as_slice() {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::client::danger::ServerCertVerifier as _;

    #[test]
    fn a_locale_names_its_region() {
        assert_eq!(region_of_locale("ja_JP").as_deref(), Some("jp"));
        assert_eq!(region_of_locale("zh-Hans_CN").as_deref(), Some("cn"));
        assert_eq!(region_of_locale("en_US@calendar=gregorian").as_deref(), Some("us"));
        assert_eq!(region_of_locale("en"), None);
        assert_eq!(region_of_locale("zh-Hans"), None);
        assert_eq!(region_of_locale("es_419"), None);
    }

    /// `#[tokio::test]` expands to `::core::…`, which this crate's `core`
    /// dependency shadows; tests build their own runtime.
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn runner_documents_requires_exact_runner_bundle() {
        assert!(validate_runner_documents_bundle("com.example.Runner.xctrunner").is_ok());
        for bundle in [
            "",
            "other.app",
            "../Runner.xctrunner",
            "com.example\0.xctrunner",
        ] {
            assert!(validate_runner_documents_bundle(bundle).is_err());
        }
    }

    #[test]
    fn runner_documents_requires_complete_without_error_then_speaks_afc() {
        block_on(async {
            for (fields, accepted) in [
                ("<key>Status</key><string>Complete</string>", true),
                ("<key>Status</key><string>Pending</string>", false),
                ("<key>Error</key><string>ApplicationLookupFailed</string>", false),
                ("<key>Status</key><string>Complete</string><key>Error</key><string>Denied</string>", false),
                ("", false),
            ] {
                let (mut host, mut peer) = tokio::io::duplex(4096);
                let device = tokio::spawn(async move {
                    let mut header = [0; 4];
                    peer.read_exact(&mut header).await.unwrap();
                    let mut body = vec![0; u32::from_be_bytes(header) as usize];
                    peer.read_exact(&mut body).await.unwrap();
                    let request = usbmux::parse_plist(std::str::from_utf8(&body).unwrap()).unwrap();
                    assert_eq!(request.get("Command").and_then(Value::as_str), Some("VendDocuments"));
                    assert_eq!(request.get("Identifier").and_then(Value::as_str), Some("com.example.Runner.xctrunner"));
                    let reply = format!("<plist version=\"1.0\"><dict>{fields}</dict></plist>");
                    peer.write_all(&frame(&reply)).await.unwrap();
                    if accepted {
                        let request = crate::afc::read_packet(&mut peer).await.unwrap();
                        assert_eq!(request.operation, crate::afc::OP_READ_DIR);
                        peer.write_all(&crate::afc::encode(request.number, crate::afc::OP_DATA, &[], b"saved.pdf\0")).await.unwrap();
                    }
                });
                let result = vend_runner_documents(&mut host, "com.example.Runner.xctrunner").await;
                assert_eq!(result.is_ok(), accepted);
                if accepted {
                    let mut afc = crate::afc::AfcClient::new(host);
                    assert_eq!(afc.read_dir("/").await.unwrap(), vec!["saved.pdf"]);
                }
                device.await.unwrap();
            }
        });
    }

    #[test]
    fn requests_are_length_prefixed_big_endian_xml_with_escaped_strings() {
        let body = request(&[("Label", LABEL), ("Request", "GetValue"), ("Key", "A&B")]);
        assert!(body.contains("<key>Request</key><string>GetValue</string>"));
        assert!(body.contains("<string>A&amp;B</string>"));
        let framed = frame(&body);
        assert_eq!(&framed[..4], &(body.len() as u32).to_be_bytes());
        assert_eq!(&framed[4..], body.as_bytes());
        // The request parses back with the same reader that reads replies.
        let parsed = usbmux::parse_plist(&body).unwrap();
        assert_eq!(parsed.get("Key").and_then(Value::as_str), Some("A&B"));
    }

    #[test]
    fn data_values_decode_across_line_breaks() {
        let reply = "<plist version=\"1.0\"><dict><key>PairRecordData</key>\
                     <data>\n\taGVs\n\tbG8=\n\t</data></dict></plist>";
        let value = usbmux::parse_plist(reply).unwrap();
        assert_eq!(
            value.get("PairRecordData").and_then(Value::as_data),
            Some(&b"hello"[..])
        );
    }

    const PEM: &str = "-----BEGIN CERTIFICATE-----\naGVs\nbG8=\n-----END CERTIFICATE-----\n";

    #[test]
    fn pem_blocks_yield_their_label_and_der() {
        assert_eq!(
            pem_to_der(PEM.as_bytes()).unwrap(),
            ("CERTIFICATE".to_string(), b"hello".to_vec())
        );
        let key = "-----BEGIN RSA PRIVATE KEY-----\nAAE=\n-----END RSA PRIVATE KEY-----";
        assert_eq!(
            pem_to_der(key.as_bytes()).unwrap(),
            ("RSA PRIVATE KEY".to_string(), vec![0, 1])
        );
        assert!(pem_to_der(b"no pem here").is_err());
        assert!(
            pem_to_der(b"-----BEGIN X-----\nAAE=\n").is_err(),
            "missing footer"
        );
    }

    fn pair_record_xml(include_buid: bool) -> String {
        use base64::Engine as _;
        let b64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
        format!(
            "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>\
             <key>DeviceCertificate</key><data>{}</data>\
             <key>HostCertificate</key><data>{}</data>\
             <key>HostID</key><string>HOST-1</string>\
             <key>HostPrivateKey</key><data>{}</data>\
             {}\
             </dict></plist>",
            b64(PEM),
            b64(PEM),
            b64("-----BEGIN PRIVATE KEY-----\nAAE=\n-----END PRIVATE KEY-----\n"),
            if include_buid {
                "<key>SystemBUID</key><string>BUID-1</string>"
            } else {
                ""
            },
        )
    }

    #[test]
    fn a_pairing_record_yields_its_ids_and_pem_blobs_and_never_prints_keys() {
        let record = PairRecord::parse(pair_record_xml(true).as_bytes()).unwrap();
        assert_eq!(record.host_id, "HOST-1");
        assert_eq!(record.system_buid, "BUID-1");
        assert!(record
            .host_private_key
            .starts_with(b"-----BEGIN PRIVATE KEY-----"));
        assert!(!format!("{record:?}").contains("PRIVATE"));
        let missing = PairRecord::parse(pair_record_xml(false).as_bytes()).unwrap_err();
        assert!(format!("{missing:#}").contains("SystemBUID"), "{missing:#}");
        assert!(PairRecord::parse(b"bplist00....").is_err());
    }

    fn mounter_reply(entries: &str) -> Value {
        usbmux::parse_plist(&format!(
            "<plist version=\"1.0\"><dict><key>EntryList</key><array>{entries}</array>\
             <key>Status</key><string>Complete</string></dict></plist>"
        ))
        .unwrap()
    }

    #[test]
    fn the_personalized_developer_image_counts_as_mounted() {
        // Shape observed on an iPhone 13, iOS 27.0.
        let reply = mounter_reply(
            "<dict><key>DiskImageType</key><string>Personalized</string>\
             <key>IsMounted</key><true/>\
             <key>MountPath</key><string>/System/Developer</string>\
             <key>PersonalizedImageType</key><string>DeveloperDiskImage</string>\
             <key>PersonalizedImageVersion</key><string>642.16</string></dict>",
        );
        assert_eq!(
            developer_image(&reply),
            Some((true, Some("Personalized".into()), Some("642.16".into())))
        );
    }

    #[test]
    fn other_or_unmounted_images_do_not_count() {
        let other = mounter_reply(
            "<dict><key>DiskImageType</key><string>Cryptex</string>\
             <key>MountPath</key><string>/private/preboot/x</string></dict>",
        );
        assert_eq!(developer_image(&other), None);
        let unmounted = mounter_reply(
            "<dict><key>PersonalizedImageType</key><string>DeveloperDiskImage</string>\
             <key>IsMounted</key><false/></dict>",
        );
        assert_eq!(developer_image(&unmounted), None);
        assert_eq!(developer_image(&mounter_reply("")), None);
    }

    #[test]
    fn lockdown_errors_name_a_stale_pairing() {
        let reply = usbmux::parse_plist(
            "<plist version=\"1.0\"><dict><key>Error</key><string>InvalidHostID</string></dict></plist>",
        )
        .unwrap();
        let error = lockdown_error(&reply, "StartSession").unwrap_err();
        assert!(
            format!("{error}").contains("trust this Mac again"),
            "{error}"
        );
        let ok = usbmux::parse_plist("<plist version=\"1.0\"><dict></dict></plist>").unwrap();
        assert!(lockdown_error(&ok, "StartSession").is_ok());
    }

    #[test]
    fn start_service_reads_the_port_and_the_ssl_flag() {
        block_on(start_service_reads_the_port_and_the_ssl_flag_body());
    }

    async fn start_service_reads_the_port_and_the_ssl_flag_body() {
        let (mut host, mut device) = tokio::io::duplex(1 << 16);
        let fake = tokio::spawn(async move {
            let mut header = [0u8; 4];
            device.read_exact(&mut header).await.unwrap();
            let mut body = vec![0u8; u32::from_be_bytes(header) as usize];
            device.read_exact(&mut body).await.unwrap();
            let reply = "<plist version=\"1.0\"><dict><key>Port</key><integer>50123</integer>\
                         <key>EnableServiceSSL</key><true/></dict></plist>";
            device.write_all(&frame(reply)).await.unwrap();
            String::from_utf8(body).unwrap()
        });
        let service = start_service(&mut host, "com.apple.syslog_relay")
            .await
            .unwrap();
        assert_eq!((service.port, service.ssl), (50123, true));
        let sent = fake.await.unwrap();
        assert!(sent.contains("<key>Service</key><string>com.apple.syslog_relay</string>"));
        assert!(sent.contains("<string>StartService</string>"));

        let (mut host, mut device) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            let mut header = [0u8; 4];
            device.read_exact(&mut header).await.unwrap();
            let mut body = vec![0u8; u32::from_be_bytes(header) as usize];
            device.read_exact(&mut body).await.unwrap();
            let reply = "<plist version=\"1.0\"><dict><key>Error</key>\
                         <string>InvalidService</string></dict></plist>";
            device.write_all(&frame(reply)).await.unwrap();
        });
        let error = start_service(&mut host, "com.apple.dt.simulatelocation")
            .await
            .err()
            .unwrap();
        assert!(format!("{error}").contains("InvalidService"), "{error}");
    }

    #[test]
    fn runner_status_yields_the_session_and_state() {
        // The shape the runner serves (RunnerRoutes.swift: `.value(statusValue(), sessionId:)`).
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n\
            {\"sessionId\":\"328381F5-0604\",\"value\":{\"state\":\"success\",\"ready\":true}}";
        assert_eq!(
            parse_runner_status(response).unwrap(),
            (Some("328381F5-0604".into()), Some("success".into()))
        );
        assert!(parse_runner_status(b"HTTP/1.1 503 Service Unavailable\r\n\r\n").is_err());
        assert!(
            parse_runner_status(b"").is_err(),
            "a closed connection is not a status"
        );
        assert!(parse_runner_status(b"HTTP/1.1 200 OK\r\n\r\nnot json").is_err());
    }

    #[test]
    fn the_verifier_accepts_only_the_pinned_device_certificate() {
        let verifier = PinnedDevice {
            certificate: b"device-cert".to_vec(),
            provider: Arc::new(rustls::crypto::ring::default_provider()),
        };
        let name = rustls::pki_types::ServerName::try_from("lockdown").unwrap();
        let now = rustls::pki_types::UnixTime::now();
        let pinned = rustls::pki_types::CertificateDer::from(b"device-cert".to_vec());
        let other = rustls::pki_types::CertificateDer::from(b"someone-else".to_vec());
        assert!(verifier
            .verify_server_cert(&pinned, &[], &name, &[], now)
            .is_ok());
        assert!(verifier
            .verify_server_cert(&other, &[], &name, &[], now)
            .is_err());
        assert!(!verifier.supported_verify_schemes().is_empty());
    }
}
