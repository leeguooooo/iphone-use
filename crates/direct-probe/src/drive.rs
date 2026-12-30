//! The input test: open Settings, go into General and back, scroll, type a
//! word into Settings' own search field and delete it again.
//!
//! A touch goes only to an element that the tree just read says belongs to
//! the Settings process this run started. Nothing is ever sent twice: a round
//! that did not work is counted, and the next one starts from a new reading.
//! It opens no page but General and changes no setting.

use crate::{
    input::{self, Input, NotOpened},
    phone::{self, STEP_LIMIT, Skipped, Stop, TREE_SERVICE, TreeClient, failed, limited, reason},
    stats::Series,
    tree::{Element, Rect},
};
use idevice::{
    IdeviceError, IdeviceService, RsdService,
    core_device::AppServiceClient,
    core_device_proxy::CoreDeviceProxy,
    provider::{RsdProvider, UsbmuxdProvider},
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout};

const SETTINGS: &str = "com.apple.Preferences";
const GENERAL: [&str; 3] = ["通用", "General", "一般"];
const ABOUT: [&str; 3] = ["关于本机", "About", "情報"];
const SEARCH: [&str; 3] = ["搜索", "Search", "検索"];
const WORD: &str = "wifi";
/// For a page to slide in before it is read.
const AFTER_INPUT: Duration = Duration::from_millis(900);
const LIMIT: Duration = Duration::from_secs(300);

#[derive(Default)]
pub struct Drive {
    pub launch: Series,
    pub input_open: Series,
    pub tap: Series,
    pub scroll: Series,
    pub keyboard: Series,
    pub typing: Series,
    pub read: Series,
    pub closed: Option<Result<(), &'static str>>,
}

fn is_one_of(text: Option<&str>, names: &[&str]) -> bool {
    text.is_some_and(|text| names.contains(&text.trim()))
}

/// What Settings shows. Text stays in here.
struct Screen {
    elements: Vec<Element>,
    size: (f64, f64),
}

impl Screen {
    /// `None` when the tree has no application of process `pid`.
    fn of(elements: Vec<Element>, pid: u64) -> Option<Self> {
        let app = elements.iter().find(|element| element.kind == "Application" && element.pid == pid)?;
        let size = app.frame.map(|frame| (frame.w, frame.h))?;
        Some(Self { elements: elements.into_iter().filter(|element| element.pid == pid).collect(), size })
    }

    /// The one element `wanted` accepts, a button rather than the text in it.
    fn only(&self, wanted: impl Fn(&Element, Rect) -> bool) -> Option<Rect> {
        let found: Vec<_> = self.elements.iter().filter_map(|e| e.frame.filter(|f| wanted(e, *f)).map(|f| (e.kind, f))).collect();
        let buttons: Vec<_> = found.iter().filter(|(kind, _)| *kind == "Button").copied().collect();
        match (&buttons[..], &found[..]) {
            ([(_, frame)], _) | ([], [(_, frame)]) => Some(*frame),
            _ => None,
        }
    }

    /// The General row, clear of the bars at the top and bottom.
    fn general(&self) -> Option<Rect> {
        let clear = 110.0..self.size.1 - 120.0;
        self.only(|e, f| is_one_of(e.label.as_deref(), &GENERAL) && f.w > self.size.0 / 2.0 && clear.contains(&f.center().1))
    }

    fn in_general(&self) -> bool {
        self.elements.iter().any(|e| is_one_of(e.label.as_deref(), &ABOUT))
    }

    fn back(&self) -> Option<Rect> {
        self.only(|e, f| e.kind == "Button" && f.center().0 < 100.0 && f.center().1 < 130.0)
    }

    fn search_field(&self) -> Option<&Element> {
        self.elements.iter().find(|e| e.kind == "SearchField" && e.frame.is_some())
    }

    fn search(&self) -> Option<Rect> {
        self.search_field()
            .and_then(|e| e.frame)
            .or_else(|| self.only(|e, _| e.kind == "Button" && is_one_of(e.label.as_deref(), &SEARCH)))
    }

    /// Whether the search field holds the typed word. A Chinese keyboard may
    /// show it in parts, "wi fi", until a candidate is picked.
    fn holds_word(&self) -> bool {
        self.search_field().is_some_and(|field| {
            [&field.value, &field.label].into_iter().flatten().any(|text| {
                let letters: String = text.chars().filter(char::is_ascii_alphabetic).collect();
                letters.eq_ignore_ascii_case(WORD)
            })
        })
    }
}

/// How far the page moved, in points: the median over what moved.
fn moved(before: &Screen, after: &Screen) -> f64 {
    let once = |screen: &Screen, label: &str| {
        let mut same = screen.elements.iter().filter(|e| e.kind != "Application" && e.label.as_deref() == Some(label));
        let frame = same.next()?.frame?;
        same.next().is_none().then_some(frame.y)
    };
    let mut by: Vec<f64> = before
        .elements
        .iter()
        .filter_map(|e| e.label.as_deref())
        .filter_map(|label| Some(once(after, label)? - once(before, label)?))
        .filter(|by| by.abs() > 1.0)
        .collect();
    by.sort_by(f64::total_cmp);
    by.get(by.len() / 2).copied().unwrap_or(0.0)
}

struct Driver<'a> {
    tunnel: AdapterHandle,
    services: RsdHandshake,
    client: TreeClient,
    pid: u64,
    report: &'a mut Drive,
}

impl Driver<'_> {
    async fn read(&mut self) -> Result<Screen, String> {
        // Reading twice is safe, unlike touching twice.
        for last in [false, true] {
            match phone::read_tree(&mut self.client, &mut Skipped::default()).await {
                Ok((took, tree)) => {
                    self.report.read.record(Ok(took));
                    match Screen::of(tree.elements, self.pid) {
                        Some(screen) => return Ok(screen),
                        None if last => return Err("settings-not-in-front".into()),
                        None => {}
                    }
                }
                Err(error) => {
                    self.report.read.record(Err(reason(&error)));
                    if last {
                        return Err("unread-screen".into());
                    }
                }
            }
        }
        unreachable!()
    }

    /// Taps `target` on the screen just read, and reads the next one.
    async fn tap(&mut self, input: &mut Input, on: &Screen, target: Option<Rect>, missing: &str) -> Result<(Duration, Screen), String> {
        let target = target.ok_or(missing)?;
        let start = Instant::now();
        input.tap(input::place(target.center(), on.size)).await.map_err(|error| reason(&error))?;
        let took = start.elapsed();
        sleep(AFTER_INPUT).await;
        Ok((took, self.read().await?))
    }

    async fn go_in_and_back(&mut self, input: &mut Input) -> Result<(), String> {
        let list = self.read().await?;
        if list.in_general() {
            return Err("not-on-the-list".into());
        }
        let (took, page) = self.tap(input, &list, list.general(), "no-general-row").await?;
        self.report.tap.record(if page.in_general() { Ok(took) } else { Err("general-did-not-open".into()) });
        if !page.in_general() {
            return Ok(());
        }
        let (took, list) = self.tap(input, &page, page.back(), "no-back-button").await?;
        let back = list.general().is_some() && !list.in_general();
        self.report.tap.record(if back { Ok(took) } else { Err("did-not-go-back".into()) });
        Ok(())
    }

    /// One slow swipe. Returns how long it took and how far the page moved.
    async fn swipe(&mut self, input: &mut Input, down: bool) -> Result<(Duration, f64), String> {
        let before = self.read().await?;
        let (width, height) = before.size;
        let (low, high) = ((width / 2.0, height * 0.65), (width / 2.0, height * 0.40));
        let (from, to) = if down { (low, high) } else { (high, low) };
        let start = Instant::now();
        input
            .drag(input::place(from, before.size), input::place(to, before.size), Duration::from_millis(500))
            .await
            .map_err(|error| reason(&error))?;
        let took = start.elapsed();
        sleep(AFTER_INPUT).await;
        Ok((took, moved(&before, &self.read().await?)))
    }

    async fn scroll(&mut self, input: &mut Input, down: bool) -> Result<(), String> {
        let (took, by) = self.swipe(input, down).await?;
        let far_enough = if down { by < -60.0 } else { by > 60.0 };
        self.report.scroll.record(if far_enough { Ok(took) } else { Err("list-did-not-move".into()) });
        Ok(())
    }

    /// The tree has only what is on the screen, and General starts below it.
    async fn show_general(&mut self, input: &mut Input) -> Result<(), String> {
        for _ in 0..5 {
            if self.read().await?.general().is_some() {
                return Ok(());
            }
            self.swipe(input, true).await?;
        }
        Err("no-general-row".into())
    }

    async fn type_and_delete(&mut self, input: &mut Input) -> Result<(), String> {
        let word: Vec<u16> = WORD.chars().filter_map(input::letter).collect();
        for (keys, there) in [(word.clone(), true), (vec![input::KEY_BACKSPACE; word.len() + 2], false)] {
            if self.read().await?.search_field().is_none() {
                return Err("no-search-field".into());
            }
            let start = Instant::now();
            input.keys(&keys).await.map_err(|error| reason(&error))?;
            let took = start.elapsed();
            sleep(AFTER_INPUT).await;
            let right = self.read().await?.holds_word() == there;
            let wrong = if there { "word-not-typed" } else { "word-not-deleted" };
            self.report.typing.record(if right { Ok(took) } else { Err(wrong.into()) });
            if !right {
                return Ok(());
            }
        }
        Ok(())
    }

    async fn run(&mut self, input: &mut Input, rounds: usize) -> Result<(), String> {
        self.show_general(input).await?;
        for _ in 0..rounds {
            self.go_in_and_back(input).await?;
        }
        for _ in 0..rounds {
            self.scroll(input, true).await?;
            self.scroll(input, false).await?;
        }
        let list = self.read().await?;
        let (took, page) = self.tap(input, &list, list.search(), "no-search-field").await?;
        let opened = page.search_field().is_some() && page.elements.iter().any(|e| e.kind == "Key");
        self.report.tap.record(if opened { Ok(took) } else { Err("search-did-not-open".into()) });
        if !opened {
            return Ok(());
        }
        let start = Instant::now();
        let attached = input.attach_keyboard(&mut self.tunnel, &mut self.services).await;
        self.report.keyboard.record(attached.as_ref().map(|()| start.elapsed()).map_err(reason));
        if attached.is_ok() {
            for _ in 0..rounds {
                self.type_and_delete(input).await?;
            }
        }
        Ok(())
    }
}

/// Starts Settings anew, on its first page. Returns its process.
async fn open_settings(tunnel: &mut AdapterHandle, services: &mut RsdHandshake) -> Result<u64, IdeviceError> {
    limited(STEP_LIMIT, async {
        let mut apps = AppServiceClient::connect_rsd(tunnel, services).await?;
        let started = apps.launch_application(SETTINGS, &[], true, false, None, None, None).await?;
        Ok(u64::from(started.pid))
    })
    .await
}

pub async fn drive(provider: &UsbmuxdProvider, rounds: usize, report: &mut Drive) -> Result<(), Stop> {
    let (mut tunnel, port) = limited(STEP_LIMIT, async {
        let proxy = CoreDeviceProxy::connect(provider).await?;
        let port = proxy.tunnel_info().server_rsd_port;
        Ok((proxy.create_software_tunnel()?.to_async_handle(), port))
    })
    .await
    .map_err(failed("opening the tunnel"))?;
    let mut services = limited(STEP_LIMIT, async { RsdHandshake::new(tunnel.connect(port).await?).await })
        .await
        .map_err(failed("listing services"))?;
    let tree_port = services
        .services
        .get(TREE_SERVICE)
        .map(|service| service.port)
        .ok_or_else(|| Stop::Missing("the phone does not offer its element tree; is the developer image mounted?".into()))?;
    let client = limited(STEP_LIMIT, async { Ok(TreeClient::new(tunnel.connect_to_service_port(tree_port).await?)) })
        .await
        .map_err(failed("opening the element tree"))?;

    let start = Instant::now();
    let mut input = Input::open(&mut tunnel, &mut services).await.map_err(|why| match why {
        NotOpened::Busy => Stop::Missing("another program is sharing the phone's screen; close it first".into()),
        NotOpened::Failed(what, error) => failed(what)(error),
    })?;
    report.input_open.record(Ok(start.elapsed()));

    let start = Instant::now();
    let opened = open_settings(&mut tunnel, &mut services).await;
    report.launch.record(opened.as_ref().map(|_| start.elapsed()).map_err(reason));
    let outcome = match opened {
        Ok(pid) => {
            sleep(AFTER_INPUT).await;
            let (tunnel, services) = (tunnel.clone(), services.clone());
            let mut driver = Driver { tunnel, services, client, pid, report };
            timeout(LIMIT, driver.run(&mut input, rounds)).await.unwrap_or(Err("over-the-time-limit".into()))
        }
        Err(_) => Err("settings-did-not-open".into()),
    };
    report.closed = Some(input.close().await);
    // Leave Settings on its first page, without the search.
    let _ = open_settings(&mut tunnel, &mut services).await;
    outcome.map_err(Stop::Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(kind: &'static str, label: &str, frame: [f64; 4]) -> Element {
        let [x, y, w, h] = frame;
        Element { pid: 7, kind, label: Some(label.into()), value: None, frame: Some(Rect { x, y, w, h }) }
    }

    fn screen(mut elements: Vec<Element>) -> Screen {
        elements.push(element("Application", "Settings", [0.0, 0.0, 390.0, 844.0]));
        Screen::of(elements, 7).unwrap()
    }

    #[test]
    fn only_elements_of_settings_are_seen() {
        let mut other = element("Button", "General", [0.0, 300.0, 390.0, 44.0]);
        other.pid = 8;
        assert!(screen(vec![other.clone()]).general().is_none());
        other.kind = "Application";
        assert!(Screen::of(vec![other], 7).is_none());
    }

    #[test]
    fn the_general_row_is_the_button_and_not_its_text_or_a_covered_one() {
        let text = element("StaticText", "通用", [60.0, 310.0, 300.0, 20.0]);
        let row = element("Button", "通用", [0.0, 300.0, 390.0, 44.0]);
        assert_eq!(screen(vec![text, row.clone()]).general(), row.frame);
        assert!(screen(vec![row.clone(), row]).general().is_none(), "two of them");
        for y in [40.0, 780.0] {
            assert!(screen(vec![element("Button", "通用", [0.0, y, 390.0, 44.0])]).general().is_none(), "under a bar");
        }
    }

    #[test]
    fn the_word_is_found_as_a_chinese_keyboard_shows_it() {
        let field = |value: &str| {
            let mut field = element("SearchField", "搜索", [16.0, 760.0, 350.0, 44.0]);
            field.value = Some(value.into());
            screen(vec![field])
        };
        assert!(field("wifi").holds_word() && field("Wi fi").holds_word());
        assert!(!field("").holds_word() && !field("wif").holds_word());
    }

    #[test]
    fn a_fixed_bar_does_not_hide_that_the_list_moved() {
        let page = |y: f64| {
            screen(vec![
                element("Button", "a", [0.0, y, 390.0, 44.0]),
                element("Button", "b", [0.0, y + 44.0, 390.0, 44.0]),
                element("SearchField", "bar", [0.0, 780.0, 390.0, 44.0]),
            ])
        };
        assert_eq!(moved(&page(400.0), &page(200.0)), -200.0);
        assert_eq!(moved(&page(400.0), &page(400.0)), 0.0);
    }
}
