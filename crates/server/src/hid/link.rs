//! The bridge line protocol: one command per line, one reply per line that
//! starts with `ok` or `err`.

use anyhow::{bail, Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// Per-command deadline. A long `move` runs on the bridge (reports paced a
/// few ms apart), so this is generous.
const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

trait Duplex: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Duplex for T {}

pub struct Link {
    reader: BufReader<Box<dyn Duplex>>,
}

/// The parsed `status` reply.
#[derive(Debug, Clone, Default)]
pub struct BridgeStatus {
    pub registered: bool,
    /// Bluetooth address of the connected host, if any. USB bridges report `usb`.
    pub host: Option<String>,
    /// The ESP32's links: plugged into the phone over USB, connected over BLE.
    /// `None` from a bridge that does not report them (Android).
    pub usb: Option<bool>,
    pub ble: Option<bool>,
    /// The connected phone's Bluetooth identity address (ESP32 over BLE),
    /// stable across connections unlike `host`.
    pub peer_id: Option<String>,
    pub raw: String,
}

impl BridgeStatus {
    /// Whether the bridge has a phone to send to.
    pub fn linked(&self) -> bool {
        match (self.usb, self.ble) {
            (None, None) => self.host.is_some(),
            (usb, ble) => usb == Some(true) || ble == Some(true),
        }
    }

    /// The connected phone's Bluetooth address, when the bridge knows it:
    /// the ESP32's BLE identity address, or the Android bridge's host.
    pub fn peer(&self) -> Option<&str> {
        if self.usb == Some(true) {
            return None;
        }
        self.peer_id
            .as_deref()
            .or(self.host.as_deref().filter(|_| self.ble.is_none()))
    }
}

impl Link {
    /// Connect and identify the bridge; a bridge that asks for it (the
    /// network one) gets `auth <token>`.
    pub async fn connect(addr: &str, token: Option<&str>) -> Result<Link> {
        let stream =
            tokio::time::timeout(std::time::Duration::from_secs(5), TcpStream::connect(addr))
                .await
                .with_context(|| format!("connect to the HID bridge at {addr} timed out"))?
                .with_context(|| format!("connect to the HID bridge at {addr}"))?;
        stream.set_nodelay(true).ok();
        Link::start(Box::new(stream), addr, token).await
    }

    /// A bridge on a serial port: the ESP32's USB-to-serial port plugged into
    /// this Mac. Opening the port does not reset the board.
    pub async fn serial(path: &str) -> Result<Link> {
        let file = open_serial(path).with_context(|| format!("open serial port {path}"))?;
        Link::start(Box::new(tokio::fs::File::from_std(file)), path, None).await
    }

    async fn start(stream: Box<dyn Duplex>, addr: &str, token: Option<&str>) -> Result<Link> {
        let mut link = Link {
            reader: BufReader::new(stream),
        };
        let hello = link.raw("hello").await?;
        if !hello.starts_with("ok iphone-use-hid ") {
            bail!("{addr} is not an iphone-use HID bridge (said {hello:?})");
        }
        if hello.split_whitespace().any(|w| w == "auth") {
            let token = token.context(
                "this bridge needs its token (`info` on its serial console): pass --token",
            )?;
            link.cmd(&format!("auth {token}"))
                .await
                .context("the bridge refused the token")?;
        }
        Ok(link)
    }

    /// Send one line, return the reply line as is.
    pub async fn raw(&mut self, line: &str) -> Result<String> {
        anyhow::ensure!(!line.contains('\n'), "a command is one line");
        let exchange = async {
            let out = self.reader.get_mut();
            out.write_all(format!("{line}\n").as_bytes()).await?;
            out.flush().await?;
            // A serial console also carries the board's boot log: skip
            // anything that is not a reply.
            loop {
                let mut reply = String::new();
                if self.reader.read_line(&mut reply).await? == 0 {
                    bail!("the HID bridge closed the connection");
                }
                let reply = reply.trim();
                if reply.starts_with("ok") || reply.starts_with("err") {
                    return Ok(reply.to_string());
                }
            }
        };
        tokio::time::timeout(COMMAND_TIMEOUT, exchange)
            .await
            .with_context(|| format!("HID bridge did not answer {line:?}"))?
    }

    /// Send one command; an `err` reply is an error.
    pub async fn cmd(&mut self, line: &str) -> Result<String> {
        let reply = self.raw(line).await?;
        match reply.strip_prefix("ok") {
            Some(rest) => Ok(rest.trim().to_string()),
            None => bail!("HID bridge refused {line:?}: {reply}"),
        }
    }

    pub async fn status(&mut self) -> Result<BridgeStatus> {
        let raw = self.cmd("status").await?;
        let field = |key: &str| {
            raw.split_whitespace()
                .find_map(|kv| kv.strip_prefix(key).and_then(|v| v.strip_prefix('=')))
                .map(str::to_owned)
        };
        let flag = |key: &str| field(key).map(|v| v == "1");
        Ok(BridgeStatus {
            registered: field("registered").as_deref() == Some("1"),
            host: field("host").filter(|h| h != "-"),
            usb: flag("usb"),
            ble: flag("ble"),
            peer_id: field("id").filter(|h| h != "-"),
            raw,
        })
    }

    /// Relative move, paced by the bridge (every report one vector).
    pub async fn move_by(&mut self, dx: i64, dy: i64) -> Result<()> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        self.cmd(&format!("move {dx} {dy}")).await.map(drop)
    }

    pub async fn scroll(&mut self, amount: i32) -> Result<()> {
        self.cmd(&format!("scroll {amount}")).await.map(drop)
    }

    pub async fn key(&mut self, modifiers: u8, usage: u8, hold_ms: u16) -> Result<()> {
        self.cmd(&format!("key {modifiers} {usage} {hold_ms}"))
            .await
            .map(drop)
    }
}

/// Open a tty raw at 115200 baud, without hanging up (resetting the board)
/// on close.
fn open_serial(path: &str) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(path)?;
    let fd = file.as_raw_fd();
    // One command at a time: the CLI and each instance's daemon may share the
    // board, and their replies would interleave.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    // SAFETY: flock on a descriptor owned by `file`.
    while unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "{path} is busy: another iphone-use process is using the board"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // SAFETY: fd is an open descriptor owned by `file`; termios is plain data.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) != 0 {
            return Err(std::io::Error::last_os_error()).context("not a serial port");
        }
        libc::cfmakeraw(&mut t);
        libc::cfsetspeed(&mut t, libc::B115200);
        t.c_cflag |= libc::CLOCAL | libc::CREAD;
        t.c_cflag &= !libc::HUPCL;
        t.c_cc[libc::VMIN] = 1;
        t.c_cc[libc::VTIME] = 0;
        if libc::tcsetattr(fd, libc::TCSANOW, &t) != 0 {
            return Err(std::io::Error::last_os_error()).context("configure the serial port");
        }
        libc::tcflush(fd, libc::TCIFLUSH);
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bridge that wants a token, like the ESP32 firmware.
    async fn fake_bridge(token: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let (sock, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(sock);
                    let mut authed = false;
                    let mut line = String::new();
                    while lines.read_line(&mut line).await.unwrap() > 0 {
                        let cmd = line.trim().to_string();
                        line.clear();
                        let reply = match cmd.as_str() {
                            "hello" => format!(
                                "ok iphone-use-hid 1 esp32{}",
                                if authed { "" } else { " auth" }
                            ),
                            c if c.starts_with("auth ") => {
                                authed = &c[5..] == token;
                                if authed {
                                    "ok".into()
                                } else {
                                    "err bad token".into()
                                }
                            }
                            _ if !authed => "err auth first".into(),
                            "status" => "ok registered=1 host=usb usb=1 ble=0".into(),
                            _ => "ok".into(),
                        };
                        lines
                            .get_mut()
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                });
            }
        });
        addr
    }

    // A plain runtime: `#[tokio::test]` expands to `core::…`, which this
    // crate's dependency named `core` shadows.
    #[test]
    fn a_network_bridge_needs_its_token() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let addr = fake_bridge("s3cret-token").await;
                let err = Link::connect(&addr, None)
                    .await
                    .err()
                    .expect("no token refused");
                assert!(format!("{err:#}").contains("--token"), "{err:#}");
                assert!(Link::connect(&addr, Some("wrong-token")).await.is_err());
                let mut link = Link::connect(&addr, Some("s3cret-token")).await.unwrap();
                let status = link.status().await.unwrap();
                assert!(status.registered);
                assert_eq!(status.host.as_deref(), Some("usb"));
                link.move_by(10, -5).await.unwrap();
            });
    }
}
