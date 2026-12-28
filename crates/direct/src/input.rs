//! Touches and keys through the phone's own HID service.
//!
//! The phone ignores such events unless a screen-sharing stream runs, so a
//! session starts the audio stream, throws its packets away, and stops it at
//! the end. The order of the calls and the waits follow the public notes of
//! HyunSeob/iphone-cli (MIT); the code is written for this repository.

use crate::{
    device::{STEP_LIMIT, connect, limited},
    gesture::Stroke,
    phone::Button,
};
use idevice::{
    IdeviceError, ReadWrite,
    core_device::{
        ButtonState, CallInfoBlob, DisplayServiceClient, IndigoHidClient, KeyboardUsage, MainKeyboardError, MainKeyboardService, TOUCHSCREEN_STATE_CONTACT,
        TOUCHSCREEN_STATE_RELEASE, UniversalHidServiceClient, build_screen_audio_offer, build_start_audio_parameters,
    },
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};
use std::time::Duration;
use tokio::{
    task::JoinHandle,
    time::{Instant, sleep, sleep_until, timeout},
};

type Hid = UniversalHidServiceClient<Box<dyn ReadWrite>>;

/// What the stream request says this side supports, as Xcode's does.
const SUPPORTED_FEATURES: u64 = 140;
/// From the phone having made its HID devices to the first touch.
const WARM_UP: Duration = Duration::from_millis(300);
const FIRST_PACKET: Duration = Duration::from_secs(3);
/// A keyboard's first key is lost when it comes sooner.
const KEYBOARD_ATTACH: Duration = Duration::from_millis(700);
/// Closing right after a release can lose the touch.
const LAST_TOUCH: Duration = Duration::from_millis(300);

/// Between two samples of a moving finger.
const SAMPLE: f64 = 16.0;

/// A place as a fraction of the screen, 0 to 65535.
type Place = (u16, u16);

/// `at` in points on a screen of `size` points.
fn place(at: (f64, f64), size: (f64, f64)) -> Place {
    let scale = |at: f64, size: f64| if size > 0.0 { (at / size * 65535.0).round().clamp(0.0, 65535.0) as u16 } else { 0 };
    (scale(at.0, size.0), scale(at.1, size.1))
}

fn keyboard_error(_: MainKeyboardError) -> IdeviceError {
    IdeviceError::UnexpectedResponse("keyboard".into())
}

pub struct Input {
    display: DisplayServiceClient<Box<dyn ReadWrite>>,
    hid: Hid,
    keyboard: Option<(Hid, MainKeyboardService)>,
    drain: JoinHandle<()>,
    buttons: Option<IndigoHidClient<Box<dyn ReadWrite>>>,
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
    pub async fn open(tunnel: &mut AdapterHandle, services: &RsdHandshake) -> Result<Self, NotOpened> {
        let at = |what| move |error| NotOpened::Failed(what, error);
        let mut display: DisplayServiceClient<_> = connect(tunnel, services).await.map_err(at("display service"))?;
        let status = limited(STEP_LIMIT, display.get_media_stream_server_status()).await.map_err(at("stream status"))?;
        if is_streaming(&status) == Some(true) {
            return Err(NotOpened::Busy);
        }
        let mut hid: Hid = connect(tunnel, services).await.map_err(at("input service"))?;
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
        let input = Self { display, hid, keyboard: None, buttons: None, drain, down: None };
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

    /// Plays touches given in points on a screen of `size` points.
    pub async fn play(&mut self, strokes: &[Stroke], size: (f64, f64)) -> Result<(), IdeviceError> {
        let start = Instant::now();
        let due = |time: f64| start + Duration::from_secs_f64(time / 1000.0);
        for stroke in strokes {
            sleep_until(due(stroke.start())).await;
            self.contact(place(stroke.at(stroke.start()), size)).await?;
            let mut time = stroke.start();
            while stroke.moves() && time + SAMPLE < stroke.end() {
                // On a slow connection samples are left out, not queued up.
                time = (time + SAMPLE).max(start.elapsed().as_secs_f64() * 1000.0).min(stroke.end());
                sleep_until(due(time)).await;
                self.contact(place(stroke.at(time), size)).await?;
            }
            sleep_until(due(stroke.end())).await;
            if stroke.moves() { self.contact(place(stroke.at(stroke.end()), size)).await? }
            self.release().await?;
        }
        // The phone still needs the connection to take the last one in.
        sleep(LAST_TOUCH).await;
        Ok(())
    }

    /// Makes the buttons ready. Nothing is pressed.
    pub async fn attach_buttons(&mut self, tunnel: &mut AdapterHandle, services: &RsdHandshake) -> Result<(), IdeviceError> {
        if self.buttons.is_none() {
            self.buttons = Some(connect(tunnel, services).await?);
            limited(STEP_LIMIT, self.hid.list_connected_services()).await?;
            sleep(WARM_UP).await;
        }
        Ok(())
    }

    pub async fn press(&mut self, button: Button) -> Result<(), IdeviceError> {
        const CONSUMER: u64 = 0x0C;
        let (usage, held) = match button {
            Button::Home => (0x40, 80),
            Button::Lock => (0x30, 200),
        };
        let buttons = self.buttons.as_mut().ok_or(IdeviceError::UnexpectedResponse("no buttons".into()))?;
        buttons.send_button(CONSUMER, usage, ButtonState::Down).await?;
        sleep(Duration::from_millis(held)).await;
        buttons.send_button(CONSUMER, usage, ButtonState::Up).await?;
        sleep(LAST_TOUCH).await;
        Ok(())
    }

    /// Adds a keyboard to the phone. The on-screen one hides meanwhile.
    pub async fn attach_keyboard(&mut self, tunnel: &mut AdapterHandle, services: &RsdHandshake) -> Result<(), IdeviceError> {
        let mut hid: Hid = connect(tunnel, services).await?;
        limited(STEP_LIMIT, hid.list_connected_services()).await?;
        sleep(WARM_UP).await;
        let keyboard = limited(STEP_LIMIT, async { hid.create_main_keyboard().await.map_err(keyboard_error) }).await?;
        self.keyboard = Some((hid, keyboard));
        sleep(KEYBOARD_ATTACH).await;
        Ok(())
    }

    /// Presses keys together and lets them go.
    pub async fn chord(&mut self, keys: &[u16]) -> Result<(), IdeviceError> {
        let Some((hid, keyboard)) = &mut self.keyboard else {
            return Err(IdeviceError::UnexpectedResponse("no keyboard".into()));
        };
        let keys = keys.iter().map(|key| KeyboardUsage::new(*key)).collect::<Result<Vec<_>, _>>().map_err(keyboard_error)?;
        // One after the other, so that Command is down before its letter.
        for count in 1..=keys.len() {
            hid.set_main_keyboard_usages(keyboard, keys[..count].iter().copied()).await.map_err(keyboard_error)?;
            sleep(Duration::from_millis(40)).await;
        }
        hid.set_main_keyboard_usages(keyboard, []).await.map_err(keyboard_error)?;
        sleep(Duration::from_millis(80)).await;
        Ok(())
    }

    /// Takes the keyboard away again, so that the on-screen one returns.
    pub async fn detach_keyboard(&mut self) -> Result<(), IdeviceError> {
        let Some((mut hid, mut keyboard)) = self.keyboard.take() else { return Ok(()) };
        limited(STEP_LIMIT, async { hid.remove_main_keyboard(&mut keyboard).await.map_err(keyboard_error) }).await
    }

    /// Lifts the finger, removes the keyboard and stops the stream. All three
    /// are tried; the first that failed is named.
    pub async fn close(mut self) -> Result<(), &'static str> {
        let lifted = limited(STEP_LIMIT, self.release()).await;
        sleep(LAST_TOUCH).await;
        let unplugged = self.detach_keyboard().await;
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
    fn another_clients_stream_is_noticed() {
        let status = |sessions: Vec<plist::Value>| {
            plist::Value::Dictionary([("sessions".to_string(), plist::Value::Array(sessions))].into_iter().collect())
        };
        assert_eq!(is_streaming(&status(vec![])), Some(false));
        assert_eq!(is_streaming(&status(vec![1.into()])), Some(true));
        assert_eq!(is_streaming(&1.into()), None);
    }
}
