//! The device side: which phone, whether it is ready, and the timed reads.
//!
//! Everything here only asks. It does not touch the screen, pair, mount an
//! image, or start or stop anything the user would notice. Input is in
//! `input` and `drive`.

use crate::{
    stats::Series,
    tree::{self, Summary, Tree},
};
use idevice::{
    IdeviceError, IdeviceService, RsdService,
    core_device::{ImageFormat, ScreenCaptureServiceClient},
    core_device_proxy::CoreDeviceProxy,
    dvt::{message::AuxValue, remote_server::RemoteServerClient},
    lockdown::LockdownClient,
    mobile_image_mounter::ImageMounter,
    provider::{IdeviceProvider, RsdProvider, UsbmuxdProvider},
    rsd::RsdHandshake,
    usbmuxd::{Connection, UsbmuxdAddr},
};
use std::{future::Future, time::Duration};
use tokio::time::{Instant, sleep, timeout, timeout_at};

const LABEL: &str = "iphone-use-direct-probe";
pub(crate) const TREE_SERVICE: &str = "com.apple.accessibility.axAuditDaemon.remoteAXService";
const SCREENSHOT_SERVICE: &str = "com.apple.coredevice.screencaptureservice";

pub(crate) const STEP_LIMIT: Duration = Duration::from_secs(12);
const TREE_LIMIT: Duration = Duration::from_secs(6);
const SCREENSHOT_LIMIT: Duration = Duration::from_secs(6);
/// The phone waits about a second of quiet before it answers. A tree that
/// comes sooner was sent for another reason and would flatter the numbers.
const ANSWER_AT_LEAST: Duration = Duration::from_millis(700);
/// Time for the slower second pass to arrive before the next request.
const SETTLE: Duration = Duration::from_millis(700);

/// Why the probe cannot go on.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    /// Something the person has to provide first.
    Missing(String),
    /// The phone or this Mac did not answer as expected.
    Failed(String),
}

#[derive(Default)]
pub struct Report {
    pub tunnel: Series,
    pub services: Series,
    pub tree_connect: Series,
    pub tree: Series,
    pub screenshot_connect: Series,
    pub screenshot: Series,
    pub empty_trees: usize,
    pub early_trees: usize,
    pub last_tree: Option<Summary>,
}

/// A reason that cannot carry device data: error texts may quote replies.
pub(crate) fn reason(error: &IdeviceError) -> String {
    match error {
        IdeviceError::Timeout => "timeout".into(),
        IdeviceError::Socket(_) => "connection".into(),
        other => format!("error-{}", other.code()),
    }
}

pub(crate) async fn limited<T>(limit: Duration, work: impl Future<Output = Result<T, IdeviceError>>) -> Result<T, IdeviceError> {
    timeout(limit, work).await.unwrap_or(Err(IdeviceError::Timeout))
}

async fn timed<T>(
    series: &mut Series,
    limit: Duration,
    work: impl Future<Output = Result<T, IdeviceError>>,
) -> Result<T, IdeviceError> {
    let start = Instant::now();
    let result = limited(limit, work).await;
    series.record(result.as_ref().map(|_| start.elapsed()).map_err(reason));
    result
}

pub(crate) fn failed(what: &str) -> impl Fn(IdeviceError) -> Stop + '_ {
    move |error| Stop::Failed(format!("{what}: {}", reason(&error)))
}

/// The one USB phone to measure. Identifiers are never printed.
pub async fn find(udid: Option<&str>) -> Result<UsbmuxdProvider, Stop> {
    let address = UsbmuxdAddr::from_env_var().map_err(|_| Stop::Failed("USBMUXD_SOCKET_ADDRESS is not valid".into()))?;
    let devices = limited(STEP_LIMIT, async { address.connect(0).await?.get_devices().await })
        .await
        .map_err(failed("asking usbmuxd for devices"))?;
    let mut usb: Vec<_> = devices
        .into_iter()
        .filter(|device| matches!(device.connection_type, Connection::Usb))
        .filter(|device| udid.is_none_or(|udid| device.udid == udid))
        .collect();
    match usb.len() {
        0 if udid.is_some() => Err(Stop::Missing("the phone given with --udid is not connected by USB".into())),
        0 => Err(Stop::Missing("no phone is connected by USB".into())),
        1 => Ok(usb.remove(0).to_provider(address, LABEL)),
        count => Err(Stop::Missing(format!("{count} devices are connected by USB; choose one with --udid"))),
    }
}

/// Checks what can be known before the tunnel. Returns the iOS version.
pub async fn check(provider: &UsbmuxdProvider) -> Result<String, Stop> {
    let pairing = limited(STEP_LIMIT, provider.get_pairing_file())
        .await
        .map_err(|_| Stop::Missing("this Mac has no pair record for the phone; the probe does not pair".into()))?;
    let (version, locked) = limited(STEP_LIMIT, async {
        let mut lockdown = LockdownClient::connect(provider).await?;
        lockdown.start_session(&pairing).await?;
        let version = lockdown.get_value(Some("ProductVersion"), None).await?;
        let locked = lockdown.get_value(Some("PasswordProtected"), None).await.ok();
        Ok((version, locked))
    })
    .await
    .map_err(failed("asking the phone for its state"))?;
    if locked.and_then(|value| value.as_boolean()) == Some(true) {
        return Err(Stop::Missing("the phone is locked; unlock it and keep the screen on".into()));
    }
    let developer_mode = limited(STEP_LIMIT, async {
        ImageMounter::connect(provider).await?.query_developer_mode_status().await
    })
    .await
    .map_err(failed("asking for Developer Mode"))?;
    if !developer_mode {
        return Err(Stop::Missing("Developer Mode is off on the phone".into()));
    }
    Ok(version.as_string().unwrap_or("unknown").to_string())
}

/// One connection from scratch, then `rounds` trees and `rounds` screenshots.
/// A failed read is counted; only a missing prerequisite ends the probe.
pub async fn measure(provider: &UsbmuxdProvider, rounds: usize, report: &mut Report) -> Result<(), Stop> {
    let opened = timed(&mut report.tunnel, STEP_LIMIT, async {
        let proxy = CoreDeviceProxy::connect(provider).await?;
        let port = proxy.tunnel_info().server_rsd_port;
        Ok((proxy.create_software_tunnel()?.to_async_handle(), port))
    })
    .await;
    let Ok((mut tunnel, port)) = opened else { return Ok(()) };
    let listed = timed(&mut report.services, STEP_LIMIT, async {
        RsdHandshake::new(tunnel.connect(port).await?).await
    })
    .await;
    let Ok(mut services) = listed else { return Ok(()) };
    let absent: Vec<_> = [TREE_SERVICE, SCREENSHOT_SERVICE]
        .into_iter()
        .filter(|name| !services.services.contains_key(*name))
        .collect();
    if !absent.is_empty() {
        return Err(Stop::Missing(format!(
            "the phone does not offer {}; its developer image is not mounted or its iOS is too old (the probe does not mount it)",
            absent.join(" and ")
        )));
    }
    let tree_port = services.services[TREE_SERVICE].port;
    read_trees(&mut tunnel, tree_port, rounds, report).await;
    take_screenshots(&mut tunnel, &mut services, rounds, report).await;
    Ok(())
}

pub(crate) type TreeClient = RemoteServerClient<Box<dyn idevice::ReadWrite>>;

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

async fn read_trees(tunnel: &mut impl RsdProvider, port: u16, rounds: usize, report: &mut Report) {
    let connected = timed(&mut report.tree_connect, STEP_LIMIT, async {
        Ok(TreeClient::new(tunnel.connect_to_service_port(port).await?))
    })
    .await;
    let Ok(mut client) = connected else { return };
    for _ in 0..rounds {
        let mut skipped = Skipped::default();
        let result = read_tree(&mut client, &mut skipped).await;
        report.early_trees += skipped.early;
        report.empty_trees += skipped.empty;
        match result {
            Ok((took, tree)) => {
                report.tree.record(Ok(took));
                report.last_tree = Some(tree.summary);
            }
            Err(error) => {
                report.tree.record(Err(reason(&error)));
                if !matches!(error, IdeviceError::Timeout) {
                    return;
                }
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Skipped {
    early: usize,
    empty: usize,
}

/// Asks for one tree and waits for the answer, then for the quiet the next
/// request needs. An unreadable answer is an unexpected response.
pub(crate) async fn read_tree(client: &mut TreeClient, skipped: &mut Skipped) -> Result<(Duration, Tree), IdeviceError> {
    let start = Instant::now();
    let result = timeout_at(start + TREE_LIMIT, async {
        // Asking to be served is the request: the phone answers with a tree.
        let yes = AuxValue::archived_value(true);
        client.call_method(0, Some("clientNeedsAccessibility:"), Some(vec![yes]), false).await?;
        loop {
            let payload = next_payload(client).await?;
            let took = start.elapsed();
            match tree::read_message(&payload) {
                tree::Message::Tree(_) if took < ANSWER_AT_LEAST => skipped.early += 1,
                tree::Message::Tree(tree) => return Ok((took, tree)),
                tree::Message::Empty => skipped.empty += 1,
                tree::Message::Other => {}
                tree::Message::Unreadable => return Err(IdeviceError::UnexpectedResponse("unreadable tree".into())),
            }
        }
    })
    .await
    .unwrap_or(Err(IdeviceError::Timeout));
    let quiet = Instant::now() + SETTLE;
    while let Ok(Ok(_)) = timeout_at(quiet, next_payload(client)).await {}
    result
}

async fn take_screenshots(
    tunnel: &mut impl RsdProvider,
    services: &mut RsdHandshake,
    rounds: usize,
    report: &mut Report,
) {
    let connected = timed(&mut report.screenshot_connect, STEP_LIMIT, ScreenCaptureServiceClient::connect_rsd(tunnel, services)).await;
    let Ok(mut client) = connected else { return };
    for _ in 0..rounds {
        let start = Instant::now();
        match limited(SCREENSHOT_LIMIT, client.take_screenshot(None, ImageFormat::Png)).await {
            // The picture is checked for its signature and dropped here.
            Ok(image) if image.starts_with(b"\x89PNG") => report.screenshot.record(Ok(start.elapsed())),
            Ok(_) => report.screenshot.record(Err("not-a-png".into())),
            Err(error) => {
                // A late answer would be taken for the next one.
                report.screenshot.record(Err(reason(&error)));
                return;
            }
        }
        sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_never_quotes_the_phone() {
        let error = IdeviceError::UnexpectedResponse("somebody's phone".into());
        assert_eq!(reason(&error), "error-13");
        assert_eq!(failed("asking")(error), Stop::Failed("asking: error-13".into()));
    }

    #[tokio::test]
    async fn a_step_that_hangs_is_counted_as_a_timeout() {
        let mut series = Series::default();
        let result: Result<(), _> = timed(&mut series, Duration::from_millis(5), std::future::pending()).await;
        assert!(matches!(result, Err(IdeviceError::Timeout)));
        assert!(series.line("step").ends_with("ok 0/1  timeout x1"));
    }
}
