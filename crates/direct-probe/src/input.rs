//! Touches and keys through the phone's own HID service.
//!
//! The phone ignores such events unless a screen-sharing stream runs, so a
//! session starts the audio stream, throws its packets away, and stops it at
//! the end. The order of the calls and the waits follow the public notes of
//! HyunSeob/iphone-cli (MIT); the code is written for this repository.

use crate::phone::{STEP_LIMIT, limited};
use idevice::{
    IdeviceError, ReadWrite, RsdService,
    core_device::{
        CallInfoBlob, DisplayServiceClient, KeyboardUsage, MainKeyboardError, MainKeyboardService, TOUCHSCREEN_STATE_CONTACT,
        TOUCHSCREEN_STATE_RELEASE, UniversalHidServiceClient, build_screen_audio_offer, build_start_audio_parameters,
    },
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};
use std::time::Duration;
use tokio::{
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};

type Hid = UniversalHidServiceClient<Box<dyn ReadWrite>>;

/// What the stream request says this side supports, as Xcode's does.
const SUPPORTED_FEATURES: u64 = 140;
/// From the phone having made its HID devices to the first touch.
const WARM_UP: Duration = Duration::from_millis(300);
const FIRST_PACKET: Duration = Duration::from_secs(3);
/// A keyboard's first key is lost when it comes sooner.
const KEYBOARD_ATTACH: Duration = Duration::from_millis(700);
const HOLD: Duration = Duration::from_millis(60);
/// Closing right after a release can lose the touch.
const LAST_TOUCH: Duration = Duration::from_millis(300);

pub const KEY_BACKSPACE: u16 = 0x2A;

/// A place as a fraction of the screen, 0 to 65535.
type Place = (u16, u16);

/// `at` in points on a screen of `size` points.
pub fn place(at: (f64, f64), size: (f64, f64)) -> Place {
    let scale = |at: f64, size: f64| if size > 0.0 { (at / size * 65535.0).round().clamp(0.0, 65535.0) as u16 } else { 0 };
    (scale(at.0, size.0), scale(at.1, size.1))
}

/// The key for a lowercase letter.
pub fn letter(letter: char) -> Option<u16> {
    letter.is_ascii_lowercase().then(|| letter as u16 - 'a' as u16 + 0x04)
}

/// Points of a drag that slows to a stop, so that the list does not fly on.
fn drag_path(from: Place, to: Place, steps: u32) -> Vec<Place> {
    let along = |from: u16, to: u16, part: f64| (f64::from(from) + (f64::from(to) - f64::from(from)) * part).round() as u16;
    (0..=steps)
        .map(|step| 1.0 - (1.0 - f64::from(step) / f64::from(steps)).powi(3))
        .map(|part| (along(from.0, to.0, part), along(from.1, to.1, part)))
        .collect()
}

fn keyboard_error(_: MainKeyboardError) -> IdeviceError {
    IdeviceError::UnexpectedResponse("keyboard".into())
}

pub struct Input {
    display: DisplayServiceClient<Box<dyn ReadWrite>>,
    hid: Hid,
    keyboard: Option<(Hid, MainKeyboardService)>,
    drain: JoinHandle<()>,
    /// Where a finger may still be down.
    down: Option<Place>,
}

/// Why no input session was opened.
pub enum NotOpened {
    /// Somebody else shares the screen; stopping our stream would end theirs.
    Busy,
    Failed(&'static str, IdeviceError),
}

fn is_streaming(status: &plist::Value) -> Option<bool> {
    Some(!status.as_dictionary()?.get("sessions")?.as_array()?.is_empty())
}

impl Input {
    pub async fn open(tunnel: &mut AdapterHandle, services: &mut RsdHandshake) -> Result<Self, NotOpened> {
        let at = |what| move |error| NotOpened::Failed(what, error);
        let mut display = limited(STEP_LIMIT, DisplayServiceClient::connect_rsd(tunnel, services)).await.map_err(at("display service"))?;
        let status = limited(STEP_LIMIT, display.get_media_stream_server_status()).await.map_err(at("stream status"))?;
        if is_streaming(&status) == Some(true) {
            return Err(NotOpened::Busy);
        }
        let mut hid = limited(STEP_LIMIT, Hid::connect_rsd(tunnel, services)).await.map_err(at("input service"))?;
        let socket = tunnel.bind_udp(0).await.map_err(|error| NotOpened::Failed("audio port", error.into()))?;
        let about = CallInfoBlob {
            call_id: 0,
            client_version: 1,
            device_type: "Mac17,7".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F71".into(),
            device_name: None,
            audio_device_uid: None,
        };
        let call = uuid::Uuid::new_v4().to_string().to_uppercase();
        let offer = build_screen_audio_offer(&call, &about).map_err(at("audio offer"))?;
        let parameters = build_start_audio_parameters(
            &tunnel.host_ip().to_string(),
            socket.local_port(),
            &tunnel.peer_ip().to_string(),
            50000,
            offer,
            SUPPORTED_FEATURES,
            uuid::Uuid::new_v4(),
        );
        let (first, first_packet) = tokio::sync::oneshot::channel();
        let drain = tokio::spawn(async move {
            let mut first = Some(first);
            while socket.recv().await.is_ok() {
                if let Some(first) = first.take() {
                    let _ = first.send(());
                }
            }
        });
        let started = limited(STEP_LIMIT, display.start_media_stream(parameters)).await;
        // From here on the stream may run, so every way out goes through close.
        let ready = async {
            started.map_err(at("audio stream"))?;
            limited(STEP_LIMIT, hid.list_connected_services()).await.map_err(at("input devices"))?;
            // The first report on a connection can get lost: spend it on a
            // release with no finger down, which does nothing.
            hid.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, 65535, 65535, None).await.map_err(at("first report"))?;
            sleep(WARM_UP).await;
            timeout(FIRST_PACKET, first_packet).await.map_err(|_| NotOpened::Failed("audio packets", IdeviceError::Timeout))?.ok();
            Ok(())
        }
        .await;
        let input = Self { display, hid, keyboard: None, drain, down: None };
        match ready {
            Ok(()) => Ok(input),
            Err(why) => {
                let _ = input.close().await;
                Err(why)
            }
        }
    }

    async fn contact(&mut self, at: Place) -> Result<(), IdeviceError> {
        self.down = Some(at);
        self.hid.send_touchscreen(TOUCHSCREEN_STATE_CONTACT, at.0, at.1, None).await
    }

    async fn release(&mut self) -> Result<(), IdeviceError> {
        if let Some(at) = self.down {
            self.hid.send_touchscreen(TOUCHSCREEN_STATE_RELEASE, at.0, at.1, None).await?;
            self.down = None;
        }
        Ok(())
    }

    pub async fn tap(&mut self, at: Place) -> Result<(), IdeviceError> {
        self.contact(at).await?;
        sleep(HOLD).await;
        self.release().await
    }

    pub async fn drag(&mut self, from: Place, to: Place, lasting: Duration) -> Result<(), IdeviceError> {
        const STEPS: u32 = 30;
        let start = Instant::now();
        for (step, at) in (0u32..).zip(drag_path(from, to, STEPS)) {
            self.contact(at).await?;
            tokio::time::sleep_until(start + lasting * step / STEPS).await;
        }
        // The last samples must say "not moving".
        for _ in 0..4 {
            sleep(Duration::from_millis(30)).await;
            self.contact(to).await?;
        }
        self.release().await
    }

    /// Adds a keyboard to the phone. The on-screen one hides meanwhile.
    pub async fn attach_keyboard(&mut self, tunnel: &mut AdapterHandle, services: &mut RsdHandshake) -> Result<(), IdeviceError> {
        let mut hid = limited(STEP_LIMIT, Hid::connect_rsd(tunnel, services)).await?;
        limited(STEP_LIMIT, hid.list_connected_services()).await?;
        sleep(WARM_UP).await;
        let keyboard = limited(STEP_LIMIT, async { hid.create_main_keyboard().await.map_err(keyboard_error) }).await?;
        self.keyboard = Some((hid, keyboard));
        sleep(KEYBOARD_ATTACH).await;
        Ok(())
    }

    pub async fn keys(&mut self, keys: &[u16]) -> Result<(), IdeviceError> {
        let Some((hid, keyboard)) = &mut self.keyboard else {
            return Err(IdeviceError::UnexpectedResponse("no keyboard".into()));
        };
        for key in keys {
            let key = KeyboardUsage::new(*key).map_err(keyboard_error)?;
            hid.main_keyboard_key_down(keyboard, key).await.map_err(keyboard_error)?;
            sleep(Duration::from_millis(40)).await;
            hid.set_main_keyboard_usages(keyboard, []).await.map_err(keyboard_error)?;
            sleep(Duration::from_millis(80)).await;
        }
        Ok(())
    }

    /// Lifts the finger, removes the keyboard and stops the stream. All three
    /// are tried; the first that failed is named.
    pub async fn close(mut self) -> Result<(), &'static str> {
        let lifted = limited(STEP_LIMIT, self.release()).await;
        sleep(LAST_TOUCH).await;
        let unplugged = match &mut self.keyboard {
            Some((hid, keyboard)) => {
                limited(STEP_LIMIT, async { hid.remove_main_keyboard(keyboard).await.map_err(keyboard_error) }).await
            }
            None => Ok(()),
        };
        let stopped = limited(STEP_LIMIT, self.display.stop_media_stream()).await;
        self.drain.abort();
        lifted.map_err(|_| "lifting the finger")?;
        unplugged.map_err(|_| "removing the keyboard")?;
        stopped.map(|_| ()).map_err(|_| "stopping the audio stream")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_become_fractions_inside_the_screen() {
        assert_eq!(place((201.0, 437.0), (402.0, 874.0)), (32768, 32768));
        assert_eq!(place((-5.0, 900.0), (402.0, 874.0)), (0, 65535));
        assert_eq!(place((10.0, 10.0), (0.0, 0.0)), (0, 0));
    }

    #[test]
    fn letters_have_their_hid_usages() {
        assert_eq!("az".chars().map(letter).collect::<Vec<_>>(), [Some(0x04), Some(0x1D)]);
        assert_eq!(letter('A'), None);
        assert_eq!(letter('中'), None);
    }

    #[test]
    fn a_drag_starts_and_ends_where_it_was_told_and_slows_down() {
        let path = drag_path((100, 60000), (100, 30000), 30);
        assert_eq!((path[0], path[30]), ((100, 60000), (100, 30000)));
        assert!(path[0].1 - path[1].1 > 1000 && path[29].1 - path[30].1 < 10);
    }

    #[test]
    fn another_clients_stream_is_noticed() {
        let status = |sessions: Vec<plist::Value>| {
            plist::Value::Dictionary([("sessions".to_string(), plist::Value::Array(sessions))].into_iter().collect())
        };
        assert_eq!(is_streaming(&status(vec![])), Some(false));
        assert_eq!(is_streaming(&status(vec![1.into()])), Some(true));
        assert_eq!(is_streaming(&1.into()), None);
    }
}
