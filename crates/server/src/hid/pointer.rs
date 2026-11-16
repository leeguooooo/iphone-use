//! Screen positions as the bridge's relative mouse moves, closing the loop on
//! screenshots.
//!
//! Ported from ESP32 iPhone Agent (cli/internal/pointer/pointer.go),
//! Copyright (c) 2026 Henry Yuan, MIT License — see LICENSE-esp32-iphone-agent
//! in this directory. https://github.com/onehumanbeing/esp32-iphone-agent
//!
//! The pointer is relative, so its position is tracked in mouse units from
//! the top-left corner; every few gestures it is pushed into the corner
//! (`home`) again to cancel drift. Coordinates are fractions of the screen.

use super::config::Calibration;
use super::keys;
use super::link::Link;
use super::locate::{changed, locate_back, Gray, Point};
use anyhow::{bail, Context, Result};
use iphone_use_mcp::client::DaemonClient;
use std::time::{Duration, Instant};

/// Pause that lets iOS's pointer acceleration wind down between moves.
const REST: Duration = Duration::from_millis(250);
/// Gestures between re-homing.
const REHOME_EVERY: u32 = 10;
/// Mouse units stepped out of the corner after `home`: the origin.
const HOME_STEP: i64 = 8;
/// Rest before lifting, so iOS adds no momentum.
const HOLD: Duration = Duration::from_millis(250);
/// Stay still after a click, so iOS sees a finished tap.
const TAP_GAP: Duration = Duration::from_millis(150);
/// Mouse units the pointer is wiggled by to find it on screen, before the
/// units per screen are known (see `nudge`).
const NUDGE: i64 = 12;
/// A bigger miss (screen fraction) is corrected before pressing.
const AIM_TOLERANCE: f64 = 0.008;
/// Bigger misses are still corrected, but not learned from.
const MAX_MISS: f64 = 0.06;
/// Measure-and-correct rounds before pressing.
const AIM_ROUNDS: u32 = 3;
/// Distances from the corner at which calibration looks for the pointer. The
/// units per screen depend on the bridge and the phone (≈100 for an ESP32
/// over BLE on an iPhone 14, ≈230 for the Android bridge on an iPhone 13,
/// ≈1100 for USB), so it walks out from a small first stop and keeps the
/// first and the last stop that are still well inside the screen.
const CALIBRATION_STOPS: [i64; 7] = [15, 30, 60, 120, 200, 320, 480];
/// Screenshot size (longest side): the 12-unit nudge must move the pointer
/// several pixels.
const FRAME_SIDE: u32 = 1000;
/// Landings kept per axis for the correction line.
const SEEN_KEEP: usize = 12;

pub struct Pointer {
    pub link: Link,
    client: DaemonClient,
    pub cal: Option<Calibration>,
    /// Position in mouse units from the corner; `None`: unknown, home first.
    pos: Option<(i64, i64)>,
    moves: u32,
    pub verbose: bool,
}

impl Pointer {
    pub fn new(link: Link, client: DaemonClient, cal: Option<Calibration>) -> Pointer {
        Pointer {
            link,
            client,
            cal,
            pos: None,
            moves: 0,
            verbose: false,
        }
    }

    fn log(&self, s: impl AsRef<str>) {
        if self.verbose {
            eprintln!("hid: {}", s.as_ref());
        }
    }

    // ---- screen --------------------------------------------------------

    async fn frame(&self) -> Result<Gray> {
        let png = self
            .client
            .screen_frame(FRAME_SIDE, true)
            .await
            .context("screenshot (the device runner must be serving)")?;
        let image = crate::redaction::decode_png(&png).context("decode the screenshot")?;
        Ok(Gray::from_rgba(image.width, image.height, &image.rgba))
    }

    /// Wait until the screen stopped changing: at least `least`, at most
    /// `most`. iOS glides the pointer to a new spot over up to a second.
    async fn settled(&self, least: Duration, most: Duration) -> Result<Gray> {
        let start = Instant::now();
        tokio::time::sleep(least).await;
        let mut last = self.frame().await?;
        while start.elapsed() < most {
            let next = self.frame().await?;
            let still = !changed(&last, &next, 0.0)
                && locate_back(
                    &last,
                    &next,
                    None,
                    Point::new(0.5, 0.5),
                    0.0,
                    Point::new(0.5, 0.5),
                )
                .is_none();
            last = next;
            if still {
                break;
            }
        }
        Ok(last)
    }

    // ---- moves ---------------------------------------------------------

    async fn send_home(&mut self) -> Result<()> {
        self.pos = None;
        self.link.cmd("home").await?;
        // iOS's acceleration carries over from the slam into the corner: a move
        // right after it went much further than the same move later.
        tokio::time::sleep(REST * 2).await;
        // Pressed into the corner the pointer is half off screen, and its first
        // move out is not like the others (on an iPhone 14 over BLE, 6 units
        // went 0.04 of the width and 15 went 0.39). A fixed step out is the
        // origin instead; the calibration's offset absorbs it.
        self.move_xy(HOME_STEP, HOME_STEP).await?;
        tokio::time::sleep(REST).await;
        self.pos = Some((0, 0));
        self.moves = 0;
        Ok(())
    }

    /// Along x, then along y. Every report of a move is the same vector, and
    /// one axis at a time keeps the units per screen the same in any
    /// direction.
    async fn move_xy(&mut self, dx: i64, dy: i64) -> Result<()> {
        if dx != 0 {
            self.cmd(&format!("move {dx} 0")).await?;
        }
        if dx != 0 && dy != 0 {
            tokio::time::sleep(REST).await;
        }
        if dy != 0 {
            self.cmd(&format!("move 0 {dy}")).await?;
        }
        Ok(())
    }

    /// One bridge command; after a failed one the position is unknown.
    async fn cmd(&mut self, line: &str) -> Result<()> {
        match self.link.cmd(line).await {
            Ok(_) => Ok(()),
            Err(e) => {
                self.pos = None;
                Err(e)
            }
        }
    }

    async fn move_to(&mut self, tx: i64, ty: i64, rehome: bool) -> Result<()> {
        if self.pos.is_none() || (rehome && self.moves >= REHOME_EVERY) {
            self.send_home().await?;
        }
        let (x, y) = self.pos.expect("homed above");
        self.pos = None; // unknown until the move succeeds
        self.move_xy(tx - x, ty - y).await?;
        self.pos = Some((tx, ty));
        self.moves += 1;
        Ok(())
    }

    // ---- calibration ---------------------------------------------------

    pub fn calibrated(&self) -> bool {
        self.cal.is_some()
    }

    fn cal(&self) -> Result<&Calibration> {
        self.cal
            .as_ref()
            .context("not calibrated yet: run `iphone-use hid calibrate`")
    }

    /// Find the pointer on screen at two known distances from the corner and
    /// fit the mapping from both.
    pub async fn calibrate(&mut self) -> Result<Calibration> {
        self.send_home().await?;
        let mut found: Vec<(i64, Point)> = Vec::new();
        let mut at = 0;
        for units in CALIBRATION_STOPS {
            self.move_xy(units - at, units - at).await?;
            at = units;
            let mut pt = self.find_pointer().await?;
            if pt.is_none() {
                pt = self.find_pointer().await?; // once more: a late frame
            }
            let Some(pt) = pt else { break };
            self.log(format!("calibration stop {units}: {pt:?}"));
            if pt.x > 0.9 || pt.y > 0.9 {
                break; // pressed against an edge: it stopped short of the stop
            }
            found.push((units, pt));
            if pt.x > 0.75 || pt.y > 0.75 {
                break; // the next stop would reach the edge
            }
        }
        self.pos = None;
        let (Some(&(ua, a)), Some(&(ub, b))) = (found.first(), found.last()) else {
            bail!("calibration: pointer not found on screen (is AssistiveTouch on and the bridge connected?)");
        };
        if found.len() < 2 {
            bail!("calibration: pointer found at one stop only");
        }
        if b.x == a.x || b.y == a.y {
            bail!("calibration: the pointer did not move between the stops");
        }
        let w = ((ub - ua) as f64 / (b.x - a.x)).round() as i64;
        let h = ((ub - ua) as f64 / (b.y - a.y)).round() as i64;
        // A stale frame gives a huge span; a real one is 55 (an ESP32 over BLE
        // on an iPhone 14: 7 pt per unit) to a few thousand units.
        if !(40..=5000).contains(&w) || !(40..=5000).contains(&h) {
            bail!("calibration: implausible span {w} x {h} (a stale frame?): try again");
        }
        let mut cal = Calibration {
            w,
            h,
            seen_x: Vec::new(),
            seen_y: Vec::new(),
            quality: None,
        };
        for (units, p) in found {
            // where each stop landed, so moves are corrected for the offset too
            remember(&mut cal.seen_x, [units as f64 / w as f64, p.x]);
            remember(&mut cal.seen_y, [units as f64 / h as f64, p.y]);
        }
        self.log(format!("calibration: span {w} x {h}"));
        self.cal = Some(cal.clone());
        Ok(cal)
    }

    /// Wiggle the pointer and find it anywhere on screen (the span may still
    /// be unknown): before, nudged, back.
    async fn find_pointer(&mut self) -> Result<Option<Point>> {
        // iOS hides an idle pointer after two seconds ("Auto-Hide Pointer"):
        // a one-unit wiggle shows it again for the first frame.
        self.cmd("move 1 0").await?;
        self.cmd("move -1 0").await?;
        let before = self
            .settled(Duration::from_millis(800), Duration::from_secs(3))
            .await?;
        let nudge = self.nudge();
        self.cmd(&format!("move {nudge} 0")).await?;
        let after = self
            .settled(Duration::from_millis(150), Duration::from_millis(800))
            .await?;
        self.cmd(&format!("move -{nudge} 0")).await?;
        let back = self
            .settled(Duration::from_millis(150), Duration::from_millis(800))
            .await?;
        // How far the nudge moved it, as a fraction of the width, once known.
        let shift = match &self.cal {
            Some(cal) if cal.w > 0 => nudge as f64 / cal.w as f64,
            _ => 0.025,
        };
        let pt = locate_back(
            &before,
            &after,
            Some(&back),
            Point::new(0.5, 0.5),
            shift,
            Point::new(0.5, 0.5),
        );
        Ok(pt.filter(|p| p.x > 0.03 && p.x < 0.97 && p.y > 0.03 && p.y < 0.97))
    }

    /// The wiggle that finds the pointer: about a tenth of the width once
    /// calibrated, clearly more than the pointer is wide so its two spots
    /// are apart, and not so far (12 units is a seventh of the width on an
    /// ESP32 over BLE) that the wiggle back misses the start.
    fn nudge(&self) -> i64 {
        match &self.cal {
            Some(cal) => (cal.w / 10).clamp(6, NUDGE),
            None => NUDGE,
        }
    }

    // ---- pointing ------------------------------------------------------

    /// The fraction to aim at so the pointer lands on `t`, from the line
    /// through the observed landings.
    fn fix(&self, t: f64, axis_y: bool) -> f64 {
        let Some(cal) = &self.cal else { return t };
        let pts = if axis_y { &cal.seen_y } else { &cal.seen_x };
        if pts.len() < 2 {
            return t;
        }
        let n = pts.len() as f64;
        let mc = pts.iter().map(|v| v[0]).sum::<f64>() / n;
        let mf = pts.iter().map(|v| v[1]).sum::<f64>() / n;
        let variance: f64 = pts.iter().map(|v| (v[0] - mc).powi(2)).sum();
        let cov: f64 = pts.iter().map(|v| (v[0] - mc) * (v[1] - mf)).sum();
        let mut a = if variance > 1e-4 { cov / variance } else { 1.0 }; // landed = a*aimed + b
        if a <= 0.85 || a >= 1.15 {
            a = 1.0;
        }
        let b = mf - a * mc;
        // After `home` the pointer rests off the corner (x ≈ 0.12 on an iPhone
        // 13; 0.24 on an iPhone 14 over BLE, with the step out), so the offset
        // is real: allow up to 0.35.
        if b.abs() < 0.35 {
            (t - b) / a
        } else {
            t
        }
    }

    fn units(&self, p: Point) -> Result<(i64, i64)> {
        let cal = self.cal()?;
        let x = (self.fix(p.x, false).clamp(0.0, 1.0) * cal.w as f64).round() as i64;
        let y = (self.fix(p.y, true).clamp(0.0, 1.0) * cal.h as f64).round() as i64;
        Ok((x, y))
    }

    /// Move the pointer to `p`. `aim`: find it on screen afterwards and fix a
    /// miss (slower).
    pub async fn point(&mut self, p: Point, aim: bool) -> Result<()> {
        anyhow::ensure!(
            (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y),
            "coordinates are fractions of the screen, 0..1"
        );
        let (tx, ty) = self.units(p)?;
        self.move_to(tx, ty, true).await?;
        if aim {
            self.aim(p).await?;
        }
        Ok(())
    }

    /// Find the real pointer on screen, fix a miss, and learn the error for
    /// later moves. iOS's acceleration is not linear (the first move after
    /// `home` goes further, and small corrections go less far per unit), so
    /// a big miss takes a second or third round.
    async fn aim(&mut self, p: Point) -> Result<()> {
        let cal = self.cal()?;
        // Screen fraction per unit for a correction: the calibration's at
        // first, then what the last correction really did (a short move goes
        // less far per unit than the long ones calibration measured).
        let (mut gx, mut gy) = (1.0 / cal.w as f64, 1.0 / cal.h as f64);
        let mut last: Option<(i64, i64, Point)> = None;
        for round in 0..AIM_ROUNDS {
            let Some(found) = self.measure(p).await? else {
                self.log(format!("aim ({:.3}, {:.3}): pointer not found", p.x, p.y));
                return Ok(());
            };
            self.log(format!(
                "aim ({:.3}, {:.3}): found ({:.3}, {:.3})",
                p.x, p.y, found.x, found.y
            ));
            if round == 0 && (found.x - p.x).abs().max((found.y - p.y).abs()) <= MAX_MISS {
                let (fx, fy) = (self.fix(p.x, false), self.fix(p.y, true));
                if let Some(cal) = &mut self.cal {
                    remember(&mut cal.seen_x, [fx, found.x]);
                    remember(&mut cal.seen_y, [fy, found.y]);
                }
            }
            if (found.x - p.x).abs() <= AIM_TOLERANCE && (found.y - p.y).abs() <= AIM_TOLERANCE {
                return Ok(());
            }
            if let Some((mx, my, was)) = last {
                gx = Self::learned_gain(gx, (found.x - was.x) / mx as f64);
                gy = Self::learned_gain(gy, (found.y - was.y) / my as f64);
            }
            let mx = ((p.x - found.x) / gx).round() as i64;
            let my = ((p.y - found.y) / gy).round() as i64;
            if mx == 0 && my == 0 {
                return Ok(()); // closer than one unit
            }
            self.move_xy(mx, my).await?;
            if let Some((x, y)) = self.pos {
                self.pos = Some((x + mx, y + my));
            }
            last = Some((mx, my, found));
        }
        Ok(())
    }

    /// Trust what a correction did, within reason: a `measured` gain (screen
    /// fraction per unit) replaces `prev` unless it is not a number (no move
    /// on that axis) or wildly off (a frame that caught the pointer mid-way).
    fn learned_gain(prev: f64, measured: f64) -> f64 {
        if measured.is_finite() && measured > prev * 0.25 && measured < prev * 4.0 {
            measured
        } else {
            prev
        }
    }

    /// Wiggle the pointer and find it, near the target first, then anywhere.
    async fn measure(&mut self, p: Point) -> Result<Option<Point>> {
        let w = self.cal()?.w;
        let nudge = self.nudge();
        let nudge = if p.x >= 0.9 { -nudge } else { nudge }; // stay clear of the screen edge
        self.cmd("move 1 0").await?; // show an auto-hidden pointer
        self.cmd("move -1 0").await?;
        let before = self
            .settled(Duration::from_millis(400), Duration::from_millis(1500))
            .await?;
        self.cmd(&format!("move {nudge} 0")).await?;
        let after = self
            .settled(Duration::from_millis(150), Duration::from_millis(800))
            .await?;
        self.cmd(&format!("move {} 0", -nudge)).await?;
        let shift = nudge as f64 / w as f64;
        // The window around the target must hold both spots of the nudge,
        // or the one inside would be taken for a merged spot.
        let reach = Point::new(0.12 + shift.abs(), 0.08);
        if let Some(pt) = locate_back(&before, &after, None, p, shift, reach) {
            return Ok(Some(pt));
        }
        Ok(locate_back(
            &before,
            &after,
            None,
            Point::new(0.5, 0.5),
            shift,
            Point::new(0.5, 0.5),
        ))
    }

    /// Move to a known point and measure the miss (fraction of the screen).
    pub async fn verify(&mut self, p: Point) -> Result<Option<f64>> {
        self.point(p, false).await?;
        let Some(found) = self.measure(p).await? else {
            return Ok(None);
        };
        let e = (found.x - p.x).abs().max((found.y - p.y).abs());
        if let Some(cal) = &mut self.cal {
            cal.quality = Some(e);
        }
        Ok(Some(e))
    }

    /// Where the pointer is now (fraction of the screen), found on screen.
    pub async fn locate(&mut self) -> Result<Point> {
        self.find_pointer()
            .await?
            .context("pointer not found on screen")
    }

    // ---- gestures ------------------------------------------------------

    /// Let go of the button and re-home, whatever state a gesture left.
    pub async fn reset(&mut self) -> Result<()> {
        self.cmd("release").await?;
        self.send_home().await
    }

    pub async fn tap(&mut self, p: Point, aim: bool, count: u32) -> Result<()> {
        self.point(p, aim).await?;
        for _ in 0..count.max(1) {
            self.cmd("click").await?;
        }
        tokio::time::sleep(TAP_GAP).await;
        Ok(())
    }

    pub async fn long_press(&mut self, p: Point, d: Duration) -> Result<()> {
        self.point(p, false).await?;
        self.cmd("press").await?;
        tokio::time::sleep(d).await;
        self.cmd("release").await
    }

    /// Press at the first point, move through the rest, release: one stroke.
    /// `hold` rests at the end first, so lists and pickers stop exactly
    /// there; system gestures (home, back) need the flick.
    pub async fn drag(&mut self, pts: &[Point], hold: bool) -> Result<()> {
        anyhow::ensure!(pts.len() >= 2, "a drag needs two points");
        self.point(pts[0], false).await?;
        self.cmd("press").await?;
        let stroke = async {
            for p in &pts[1..] {
                let (tx, ty) = self.units(*p)?;
                self.move_to(tx, ty, false).await?; // never home mid-drag
            }
            if hold {
                tokio::time::sleep(HOLD).await;
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        let released = self.link.cmd("release").await.map(drop);
        stroke.and(released)
    }

    /// A real home-bar flick (a flick, not a rest: resting opens the app
    /// switcher).
    pub async fn home_swipe(&mut self) -> Result<()> {
        let r = self
            .drag(&[Point::new(0.5, 0.995), Point::new(0.5, 0.15)], false)
            .await;
        self.pos = None; // edge clamping invalidates the tracked position
        r
    }

    /// Go to the Home Screen: the consumer-control Home key, then ⌘H, then the
    /// flick up from the home bar, each until the screen really changes (the
    /// bridge acknowledges a key iOS ignores).
    pub async fn go_home(&mut self) -> Result<()> {
        for attempt in 0..3 {
            let before = self.frame().await.ok();
            let sent = match attempt {
                0 => self.cmd("homescreen").await,
                1 => self.key("cmd+h").await,
                _ => self.home_swipe().await,
            };
            if let Err(e) = sent {
                self.log(format!("go home attempt {attempt}: {e:#}"));
                continue;
            }
            let Some(before) = before else { return Ok(()) };
            if self.changed_since(&before).await {
                return Ok(());
            }
        }
        bail!("the Home Screen did not come up (Home key, ⌘H and the swipe up all left the screen as it was)")
    }

    async fn changed_since(&self, before: &Gray) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        tokio::time::sleep(Duration::from_millis(300)).await;
        while Instant::now() < deadline {
            match self.frame().await {
                Ok(f) if changed(before, &f, 0.05) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
        false
    }

    pub async fn type_text(&mut self, text: &str) -> Result<()> {
        let unsupported: String = text
            .chars()
            .filter(|c| keys::for_char(*c).is_none())
            .collect();
        if !unsupported.is_empty() {
            bail!("the keyboard bridge types US-ASCII only; cannot type {unsupported:?}");
        }
        for c in text.chars() {
            let (mods, usage) = keys::for_char(c).expect("checked above");
            self.link.key(mods, usage, 20).await?;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Ok(())
    }

    pub async fn key(&mut self, name: &str) -> Result<()> {
        let (mods, usage) = keys::named(name).with_context(|| format!("unknown key {name:?}"))?;
        self.link.key(mods, usage, 40).await
    }
}

fn remember(seen: &mut Vec<[f64; 2]>, sample: [f64; 2]) {
    seen.push(sample);
    if seen.len() > SEEN_KEEP {
        seen.remove(0);
    }
}
