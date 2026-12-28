//! The real phone, over USB: tunnel, service list, and one connection per
//! service that is used.
//!
//! A read that fails is tried once more on a new connection. Input is not:
//! once something went out, a failure means "may have arrived".

use crate::{
    clipboard,
    gesture::Stroke,
    input::{Input, NotOpened},
    phone::{Button, Phone, Trouble},
    tree::{self, Tree},
    typing::{COMMAND, KEY_V, Typed},
};
use idevice::{
    IdeviceError, IdeviceService, RsdService,
    core_device::{AppListEntry, AppServiceClient, CoreDeviceError, ImageFormat, ScreenCaptureServiceClient},
    core_device_proxy::CoreDeviceProxy,
    dvt::{message::AuxValue, remote_server::RemoteServerClient},
    lockdown::LockdownClient,
    provider::{IdeviceProvider, RsdProvider, UsbmuxdProvider},
    rsd::RsdHandshake,
    services::{amfi::AmfiClient, cryptexd::{Cryptex1Assets, install_ddi}},
    tcp::handle::AdapterHandle,
    usbmuxd::{Connection, UsbmuxdAddr},
};
use std::{collections::HashMap, future::Future, pin::Pin, time::Duration};
use tokio::time::{Instant, sleep, timeout, timeout_at};

const LABEL: &str = "iphone-use-direct";
const TREE_SERVICE: &str = "com.apple.accessibility.axAuditDaemon.remoteAXService";

const IMAGE_SERVICE: &str = "com.apple.security.cryptexd.remote";
/// Includes the upload and Apple's signature.
const MOUNT_LIMIT: Duration = Duration::from_secs(180);

pub(crate) const STEP_LIMIT: Duration = Duration::from_secs(12);
const TREE_LIMIT: Duration = Duration::from_secs(6);
const SCREENSHOT_LIMIT: Duration = Duration::from_secs(6);
/// The phone waits about a second of quiet before it answers. A tree that
/// comes sooner was sent for another reason and may be out of date.
const ANSWER_AT_LEAST: Duration = Duration::from_millis(700);
/// A slower second pass follows each tree; the next request waits for it.
const SETTLE: Duration = Duration::from_millis(700);
/// For the app to take the text from the clipboard.
const AFTER_PASTE: Duration = Duration::from_millis(500);
const CLOSE_LIMIT: Duration = Duration::from_secs(5);
/// Unused input is given up: it runs an audio stream and keeps others out.
const INPUT_IDLE: Duration = Duration::from_secs(20);
const SIGTERM: u32 = 15;

pub(crate) async fn limited<T>(limit: Duration, work: impl Future<Output = Result<T, IdeviceError>>) -> Result<T, IdeviceError> {
    timeout(limit, work).await.unwrap_or(Err(IdeviceError::Timeout))
}

/// Connects to the phone's service of this kind. Boxed, since the compiler
/// does not see that the library's own way of connecting can change threads.
pub(crate) fn connect<'a, S: RsdService + 'a>(
    tunnel: &'a mut AdapterHandle,
    services: &'a RsdHandshake,
) -> Pin<Box<dyn Future<Output = Result<S, IdeviceError>> + Send + 'a>> {
    let port = services.services.get(S::rsd_service_name().as_ref()).map(|service| service.port);
    Box::pin(limited(STEP_LIMIT, async move {
        let port = port.ok_or_else(|| IdeviceError::UnexpectedResponse("no such service".into()))?;
        S::from_stream(tunnel.connect_to_service_port(port).await?).await
    }))
}

/// A reason that cannot carry device data: error texts may quote replies.
fn reason(error: &IdeviceError) -> String {
    match error {
        IdeviceError::Timeout => "no answer in time".into(),
        IdeviceError::Socket(_) => "the connection broke".into(),
        other => format!("error {}", other.code()),
    }
}

fn unread(what: &str) -> impl Fn(IdeviceError) -> Trouble + '_ {
    move |error| Trouble::Unread(format!("{what}: {}", reason(&error)))
}

fn not_sent(what: &str) -> impl Fn(IdeviceError) -> Trouble + '_ {
    move |error| Trouble::NotSent(format!("{what}: {}", reason(&error)))
}

fn maybe_sent(what: &str) -> impl Fn(IdeviceError) -> Trouble + '_ {
    move |error| Trouble::MaybeSent(format!("{what}: {}", reason(&error)))
}

/// A failure before any input goes out.
fn before_input(trouble: Trouble) -> Trouble {
    match trouble {
        Trouble::Unread(why) => Trouble::NotSent(why),
        other => other,
    }
}

type TreeClient = RemoteServerClient<Box<dyn idevice::ReadWrite>>;

struct Link {
    tunnel: AdapterHandle,
    services: RsdHandshake,
    tree: TreeClient,
    /// Until when the tree connection may still bring answers to the last
    /// request.
    quiet_from: Instant,
    input: Option<Input>,
    input_used: Instant,
}

/// The next tree message's payload; other calls from the phone are skipped.
async fn next_payload(client: &mut TreeClient) -> Result<Vec<u8>, IdeviceError> {
    loop {
        let message = client.read_message(0).await?;
        if message.data.as_ref().and_then(|data| data.as_string()) != Some("processDataFromRemoteDevice:") {
            continue;
        }
        if let Some(AuxValue::Array(bytes)) = message.aux.and_then(|aux| aux.values.into_iter().next()) {
            return Ok(bytes);
        }
    }
}

/// A tunnel to the phone and the services it offers through it.
async fn open_tunnel(provider: &UsbmuxdProvider) -> Result<(AdapterHandle, RsdHandshake), Trouble> {
    let (mut tunnel, port) = limited(STEP_LIMIT, async {
        let proxy = CoreDeviceProxy::connect(provider).await?;
        let port = proxy.tunnel_info().server_rsd_port;
        Ok((proxy.create_software_tunnel()?.to_async_handle(), port))
    })
    .await
    .map_err(unread("the phone did not open a tunnel; it must be unlocked, trust this Mac and have Developer Mode on"))?;
    let services = limited(STEP_LIMIT, async { RsdHandshake::new(tunnel.connect(port).await?).await })
        .await
        .map_err(unread("the phone did not list its services"))?;
    Ok((tunnel, services))
}

impl Link {
    async fn open(provider: &UsbmuxdProvider) -> Result<Self, Trouble> {
        let (mut tunnel, services) = open_tunnel(provider).await?;
        let port = services.services.get(TREE_SERVICE).map(|service| service.port).ok_or_else(|| {
            Trouble::Unread("the phone does not offer its screen contents: its developer image is not mounted (it is gone after every restart; run iphone-use-direct mount), or its iOS is too old".into())
        })?;
        let tree = limited(STEP_LIMIT, async { Ok(TreeClient::new(tunnel.connect_to_service_port(port).await?)) })
            .await
            .map_err(unread("the phone did not open its screen contents"))?;
        let now = Instant::now();
        Ok(Self { tunnel, services, tree, quiet_from: now, input: None, input_used: now })
    }

    async fn read_tree(&mut self) -> Result<Tree, IdeviceError> {
        while let Ok(late) = timeout_at(self.quiet_from, next_payload(&mut self.tree)).await { late?; }
        let start = Instant::now();
        let tree = limited(TREE_LIMIT, async {
            // Asking to be served is the request: the phone answers with a tree.
            let yes = AuxValue::archived_value(true);
            self.tree.call_method(0, Some("clientNeedsAccessibility:"), Some(vec![yes]), false).await?;
            loop {
                let payload = next_payload(&mut self.tree).await?;
                match tree::read_message(&payload) {
                    tree::Message::Tree(tree) if start.elapsed() >= ANSWER_AT_LEAST => return Ok(tree),
                    tree::Message::Unreadable => return Err(IdeviceError::UnexpectedResponse("unreadable tree".into())),
                    _ => {}
                }
            }
        })
        .await;
        self.quiet_from = Instant::now() + SETTLE;
        tree
    }

    async fn screenshot(&mut self) -> Result<Vec<u8>, IdeviceError> {
        // A connection of its own: a late answer would be taken for the next.
        limited(SCREENSHOT_LIMIT, async {
            let mut client = connect::<ScreenCaptureServiceClient<_>>(&mut self.tunnel, &self.services).await?;
            let image = client.take_screenshot(None, ImageFormat::Png).await?;
            if image.starts_with(b"\x89PNG") { Ok(image) } else { Err(IdeviceError::UnexpectedResponse("not a PNG".into())) }
        })
        .await
    }

    async fn apps(&mut self) -> Result<AppServiceClient<Box<dyn idevice::ReadWrite>>, IdeviceError> {
        connect(&mut self.tunnel, &self.services).await
    }

    /// The running processes and the bundle ids that belong to them.
    async fn running(&mut self) -> Result<Vec<(u64, String)>, IdeviceError> {
        let mut client = self.apps().await?;
        let apps = limited(STEP_LIMIT, client.list_apps(false, true, true, true, true)).await?;
        let processes = limited(STEP_LIMIT, client.list_processes()).await?;
        Ok(processes
            .into_iter()
            .filter_map(|process| Some((u64::from(process.pid), bundle_of(&apps, &process.executable_url?.relative)?)))
            .collect())
    }

    /// The input session, opened when there is none. Nothing is sent.
    async fn ready(&mut self) -> Result<&mut Input, Trouble> {
        if self.input.is_none() {
            let input = Input::open(&mut self.tunnel, &self.services).await.map_err(|why| match why {
                NotOpened::Busy => Trouble::NotSent("another program is sharing the phone's screen; close it first".into()),
                NotOpened::Failed(what, error) => not_sent(what)(error),
            })?;
            self.input = Some(input);
        }
        self.input_used = Instant::now();
        Ok(self.input.as_mut().expect("opened above"))
    }

    async fn close_input(&mut self) {
        if let Some(input) = self.input.take()
            && !matches!(timeout(CLOSE_LIMIT, input.close()).await, Ok(Ok(())))
        {
            eprintln!("warning: the phone's input session did not close cleanly");
        }
    }

    async fn enter(&mut self, typed: &[Typed]) -> Result<(), Trouble> {
        self.ready().await?;
        let pastes = typed.iter().any(|typed| matches!(typed, Typed::Paste(_)));
        let before = match pastes {
            true => Some(clipboard::look(&mut self.tunnel, &self.services).await.map_err(not_sent("reading the clipboard"))?),
            false => None,
        };
        let Self { tunnel, services, input, .. } = self;
        let Some(input) = input else { return Err(Trouble::NotSent("no input session".into())) };
        input.attach_keyboard(tunnel, services).await.map_err(not_sent("adding a keyboard"))?;
        let mut writes = clipboard::Writes::default();
        let mut sent = false;
        let mut result = Ok(());
        for typed in typed {
            let step = match typed {
                Typed::Keys(keys) => {
                    sent = true;
                    input.chord(keys).await
                }
                Typed::Paste(text) => {
                    let write = clipboard::put_text(tunnel, services, text).await;
                    writes.record(text, write.is_ok());
                    match write {
                        Ok(()) => {
                            sent = true;
                            let pressed = input.chord(&[COMMAND, KEY_V]).await;
                            sleep(AFTER_PASTE).await;
                            pressed
                        }
                        Err(error) => Err(error),
                    }
                }
            };
            if let Err(error) = step {
                result = Err(if sent { maybe_sent("typing")(error) } else { not_sent("setting the clipboard")(error) });
                break;
            }
        }
        if let Some(before) = &before {
            match clipboard::restore(tunnel, services, before, &writes).await {
                Err(_) => eprintln!("warning: the phone's clipboard could not be put back"),
                Ok(true) if *before == clipboard::Content::Foreign => {
                    eprintln!("warning: the phone's clipboard held something that could not be read, so it was cleared after typing");
                }
                Ok(_) => {}
            }
        }
        // The text is in; a keyboard that stays is dealt with by the caller.
        if result.is_ok() && input.detach_keyboard().await.is_err() { self.close_input().await }
        result
    }
}

fn plain_path(url: &str) -> String {
    let path = url.strip_prefix("file://").unwrap_or(url);
    let (mut bytes, mut rest) = (Vec::with_capacity(path.len()), path.as_bytes());
    while let [first, after @ ..] = rest {
        let code = (*first == b'%').then(|| after.get(..2)).flatten().and_then(|code| std::str::from_utf8(code).ok());
        match code.and_then(|code| u8::from_str_radix(code, 16).ok()) {
            Some(byte) => (bytes.push(byte), rest = &after[2..]),
            None => (bytes.push(*first), rest = after),
        };
    }
    let path = String::from_utf8_lossy(&bytes);
    let path = path.trim_end_matches('/');
    path.strip_prefix("/private").unwrap_or(path).to_string()
}

/// The app whose own program is at `executable`.
fn bundle_of(apps: &[AppListEntry], executable: &str) -> Option<String> {
    let executable = plain_path(executable);
    let folder = executable.rsplit_once('/')?.0;
    if executable.ends_with("/SpringBoard.app/SpringBoard") { return Some("com.apple.springboard".into()) }
    apps.iter().find(|app| plain_path(&app.path) == folder).map(|app| app.bundle_identifier.clone())
}

/// One phone, by its UDID or the only one connected by USB.
pub struct Device {
    udid: Option<String>,
    link: Option<Link>,
    /// Known processes of this connection.
    bundles: HashMap<u64, Option<String>>,
}

impl Device {
    pub fn new(udid: Option<String>) -> Self {
        Self { udid, link: None, bundles: HashMap::new() }
    }

    async fn provider(&self) -> Result<UsbmuxdProvider, Trouble> {
        let address = UsbmuxdAddr::from_env_var().map_err(|_| Trouble::Unread("USBMUXD_SOCKET_ADDRESS is not valid".into()))?;
        let devices = limited(STEP_LIMIT, async { address.connect(0).await?.get_devices().await })
            .await
            .map_err(unread("this Mac did not list its devices"))?;
        let mut usb: Vec<_> = devices
            .into_iter()
            .filter(|device| matches!(device.connection_type, Connection::Usb))
            .filter(|device| self.udid.as_ref().is_none_or(|udid| device.udid == *udid))
            .collect();
        match usb.len() {
            0 => Err(Trouble::Unread("the phone is not connected by USB".into())),
            1 => Ok(usb.remove(0).to_provider(address, LABEL)),
            count => Err(Trouble::Unread(format!("{count} phones are connected by USB; choose one with --udid"))),
        }
    }

    /// Whether Developer Mode is on. If not, its switch is made to appear in
    /// Settings, which otherwise only Xcode does. Switching it on is up to the
    /// user, on the phone.
    pub async fn developer_mode(&self) -> Result<bool, Trouble> {
        let provider = self.provider().await?;
        let on = limited(STEP_LIMIT, async { AmfiClient::connect(&provider).await?.get_developer_mode_status().await })
            .await
            .map_err(unread("asking for Developer Mode; the phone must be unlocked and trust this Mac"))?;
        if !on {
            limited(STEP_LIMIT, async { AmfiClient::connect(&provider).await?.reveal_developer_mode_option_in_ui().await })
                .await
                .map_err(unread("showing the Developer Mode switch"))?;
        }
        Ok(on)
    }

    /// Whether the phone offers what its developer image brings.
    pub async fn image_mounted(&self) -> Result<bool, Trouble> {
        let (_tunnel, services) = open_tunnel(&self.provider().await?).await?;
        if services.services.contains_key(TREE_SERVICE) { return Ok(true) }
        if services.services.contains_key(IMAGE_SERVICE) { return Ok(false) }
        Err(Trouble::Unread("this phone's iOS does not take this kind of developer image; iOS 27 is needed".into()))
    }

    /// Has Apple sign the image for this phone and mounts it.
    pub async fn mount(&self, image: &Cryptex1Assets) -> Result<(), Trouble> {
        let (mut tunnel, mut services) = open_tunnel(&self.provider().await?).await?;
        limited(MOUNT_LIMIT, install_ddi(&mut tunnel, &mut services, image)).await.map_err(maybe_sent("mounting the developer image"))?;
        // Its services take a moment to show up, and only in a new tunnel.
        for _ in 0..10 {
            sleep(Duration::from_secs(1)).await;
            if self.image_mounted().await.is_ok_and(|mounted| mounted) { return Ok(()) }
        }
        Err(Trouble::Unread("the developer image is mounted, but the phone does not offer its screen contents; restart the phone and mount it again".into()))
    }

    async fn link(&mut self) -> Result<&mut Link, Trouble> {
        if self.link.is_none() {
            self.bundles.clear();
            self.link = Some(Link::open(&self.provider().await?).await?);
        }
        Ok(self.link.as_mut().expect("opened above"))
    }

    /// Gives the connection up after a failure; the next call opens another.
    async fn drop_link(&mut self) {
        if let Some(mut link) = self.link.take() { link.close_input().await }
    }

    /// Hands on the outcome of input. After a failure nothing is kept.
    async fn after_input(&mut self, result: Result<(), Trouble>) -> Result<(), Trouble> {
        match &mut self.link {
            Some(link) if result.is_ok() => link.input_used = Instant::now(),
            _ => self.drop_link().await,
        }
        result
    }
}

impl Phone for Device {
    async fn locked(&mut self) -> Result<bool, Trouble> {
        let provider = self.provider().await?;
        let value = limited(STEP_LIMIT, async {
            let pairing = provider.get_pairing_file().await?;
            let mut lockdown = LockdownClient::connect(&provider).await?;
            lockdown.start_session(&pairing).await?;
            lockdown.get_value(Some("PasswordProtected"), None).await
        })
        .await
        .map_err(unread("asking whether the phone is locked"))?;
        value.as_boolean().ok_or_else(|| Trouble::Unread("the phone did not say whether it is locked".into()))
    }

    async fn tree(&mut self) -> Result<Tree, Trouble> {
        let first = self.link().await?.read_tree().await;
        if let Ok(tree) = first { return Ok(tree) }
        self.drop_link().await;
        let second = self.link().await?.read_tree().await;
        if second.is_err() { self.drop_link().await }
        second.map_err(unread("reading the screen"))
    }

    async fn screenshot(&mut self) -> Result<Vec<u8>, Trouble> {
        let first = self.link().await?.screenshot().await;
        if let Ok(image) = first { return Ok(image) }
        self.drop_link().await;
        let second = self.link().await?.screenshot().await;
        if second.is_err() { self.drop_link().await }
        second.map_err(unread("taking a screenshot"))
    }

    async fn bundles(&mut self, pids: Vec<u64>) -> Result<Vec<Option<String>>, Trouble> {
        self.link().await?;
        if pids.iter().any(|pid| !self.bundles.contains_key(pid)) {
            let running = self.link().await?.running().await.map_err(unread("listing the apps"))?;
            self.bundles = running.into_iter().map(|(pid, bundle)| (pid, Some(bundle))).collect();
            // Asking again would not help with these.
            for pid in &pids { self.bundles.entry(*pid).or_default(); }
        }
        Ok(pids.iter().map(|pid| self.bundles.get(pid).cloned().flatten()).collect())
    }

    async fn touch(&mut self, strokes: Vec<Stroke>, size: (f64, f64)) -> Result<(), Trouble> {
        let input = self.link().await.map_err(before_input)?.ready().await?;
        let result = input.play(&strokes, size).await.map_err(maybe_sent("touching the screen"));
        self.after_input(result).await
    }

    async fn enter(&mut self, typed: Vec<Typed>) -> Result<(), Trouble> {
        let result = self.link().await.map_err(before_input)?.enter(&typed).await;
        self.after_input(result).await
    }

    async fn press(&mut self, button: Button) -> Result<(), Trouble> {
        let link = self.link().await.map_err(before_input)?;
        link.ready().await?;
        let Link { tunnel, services, input, .. } = link;
        let result = match input {
            None => Err(Trouble::NotSent("no input session".into())),
            Some(input) => match input.attach_buttons(tunnel, services).await {
                Err(error) => Err(not_sent("the phone's buttons")(error)),
                Ok(()) => input.press(button).await.map_err(maybe_sent("pressing a button")),
            },
        };
        self.after_input(result).await
    }

    async fn launch(&mut self, bundle: String) -> Result<(), Trouble> {
        let mut apps = self.link().await.map_err(before_input)?.apps().await.map_err(not_sent("asking to open an app"))?;
        let started = limited(STEP_LIMIT, apps.launch_application(bundle.clone(), &[], false, false, None, None, None)).await;
        match started {
            Ok(started) => {
                self.bundles.insert(started.pid.into(), Some(bundle));
                Ok(())
            }
            Err(IdeviceError::CoreDevice(CoreDeviceError::DeviceError(_))) => {
                Err(Trouble::NotSent("the phone refused to open the app; is it installed, and the phone unlocked?".into()))
            }
            Err(error) => {
                self.drop_link().await;
                Err(maybe_sent("opening an app")(error))
            }
        }
    }

    async fn quit(&mut self, bundle: String) -> Result<bool, Trouble> {
        let link = self.link().await.map_err(before_input)?;
        let running = link.running().await.map_err(not_sent("listing the apps"))?;
        let Some((pid, _)) = running.into_iter().find(|(_, running)| *running == bundle) else { return Ok(false) };
        let pid = u32::try_from(pid).map_err(|_| Trouble::NotSent("the app has no usable process number".into()))?;
        let mut apps = link.apps().await.map_err(not_sent("asking to close an app"))?;
        let sent = limited(STEP_LIMIT, apps.send_signal(pid, SIGTERM)).await;
        sent.map(|_| true).map_err(maybe_sent("closing an app"))
    }

    async fn rest(&mut self, at_once: bool) {
        if let Some(link) = &mut self.link
            && (at_once || link.input_used.elapsed() > INPUT_IDLE)
        {
            link.close_input().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(path: &str, bundle: &str) -> AppListEntry {
        AppListEntry {
            is_removable: true,
            name: String::new(),
            is_first_party: false,
            path: path.into(),
            bundle_identifier: bundle.into(),
            is_developer_app: false,
            bundle_version: None,
            is_internal: false,
            is_hidden: false,
            is_app_clip: false,
            version: None,
        }
    }

    #[test]
    fn a_process_belongs_to_the_app_whose_folder_it_is_in() {
        let apps = [app("file:///private/var/x/My%20App.app/", "com.example.my"), app("/Applications/Preferences.app", "com.apple.Preferences")];
        let of = |path: &str| bundle_of(&apps, path);
        assert_eq!(of("/var/x/My App.app/My App").as_deref(), Some("com.example.my"));
        assert_eq!(of("file:///private/Applications/Preferences.app/Preferences").as_deref(), Some("com.apple.Preferences"));
        assert_eq!(of("/var/x/My App.app/PlugIns/Share.appex/Share"), None, "an extension is not the app");
        assert_eq!(of("/System/Library/CoreServices/SpringBoard.app/SpringBoard").as_deref(), Some("com.apple.springboard"));
        assert_eq!(of("launchd"), None);
        assert_eq!(plain_path("/a%2"), "/a%2");
    }

    #[test]
    fn a_reason_never_quotes_the_phone() {
        let error = || IdeviceError::UnexpectedResponse("somebody's phone".into());
        assert_eq!(unread("asking")(error()), Trouble::Unread("asking: error 13".into()));
        assert_eq!(maybe_sent("asking")(error()), Trouble::MaybeSent("asking: error 13".into()));
    }

    #[test]
    fn failing_to_connect_before_input_means_nothing_was_sent() {
        assert_eq!(before_input(Trouble::Unread("x".into())), Trouble::NotSent("x".into()));
        assert_eq!(before_input(Trouble::MaybeSent("x".into())), Trouble::MaybeSent("x".into()));
    }
}
