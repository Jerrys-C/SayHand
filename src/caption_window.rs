//! The window with the subtitles, near the lower edge of the display the user looks at. Clicks go through it. It is left out of captures: what a
//! video says must not get to the model by way of a picture either. If Windows cannot do that, there is no window.
//!
//! This is a part of `captions`, like the sound and the files.
use crate::annotate::{Draw, Measure, Rf, Rgb};
use crate::annotate_window::Private;
use crate::overlay::scaling;
use crate::ui::t;
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

/// In pixels at 100 % scaling: the letters, the space around them, between two lines, and to the edge of the display.
const FONT: f32 = 24.0;
const PAD: (f32, f32) = (16.0, 7.0);
const APART: f32 = 6.0;
const EDGE: f32 = 56.0;
/// So much of the width of the display it takes at most.
const WIDE: f32 = 0.7;
const WHITE: Rgb = Rgb(255, 255, 255);
const PLATE: Rgb = Rgb(20, 22, 28);

/// It is there as long as this is, and only to be seen while there are words in it.
pub(super) struct Window(Sender<String>);

impl Window {
    /// `lines`: so many of them at a time.
    pub(super) fn open(lines: usize) -> Result<Self> {
        let ((tx, rx), (up_tx, up)) = (channel(), channel());
        std::thread::spawn(move || match Private::new() {
            Ok(w) => {
                let _ = up_tx.send(Ok(()));
                serve(w, &rx, lines);
            }
            Err(e) => drop(up_tx.send(Err(e))),
        });
        up.recv().context("字幕窗的线程退出")?.context(t("字幕窗无法从截图中排除，所以没有打开", "The subtitles cannot be left out of screenshots, so they are not shown"))?;
        Ok(Self(tx))
    }

    pub(super) fn say(&self, words: String) {
        let _ = self.0.send(words);
    }
}

/// So long it takes to read this.
fn stays(words: &str) -> Duration {
    Duration::from_millis(2000 + 130 * words.chars().count() as u64).clamp(Duration::from_secs(4), Duration::from_secs(10))
}

/// The newest lines, and until when each of them stays.
struct Lines {
    most: usize,
    all: VecDeque<(String, Instant)>,
}

impl Lines {
    fn add(&mut self, words: String, now: Instant) {
        let until = now + stays(&words);
        self.all.push_back((words, until));
        while self.all.len() > self.most.max(1) {
            self.all.pop_front();
        }
    }

    /// True: some have been there for long enough.
    fn go(&mut self, now: Instant) -> bool {
        let n = self.all.len();
        self.all.retain(|l| l.1 > now);
        n != self.all.len()
    }

    fn next(&self, now: Instant) -> Duration {
        self.all.iter().map(|l| l.1.saturating_duration_since(now)).min().unwrap_or(Duration::MAX)
    }
}

fn serve(mut w: Private, rx: &Receiver<String>, most: usize) {
    let mut lines = Lines { most, all: VecDeque::new() };
    loop {
        // a window that never looks at its messages counts as one that hangs
        let mut new = match rx.recv_timeout(lines.next(Instant::now()).min(Duration::from_millis(500))) {
            Ok(words) => {
                lines.add(words, Instant::now());
                true
            }
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        while let Ok(words) = rx.try_recv() {
            lines.add(words, Instant::now());
        }
        w.pump();
        new |= lines.go(Instant::now());
        if new {
            let (screen, k) = display();
            let (draws, area) = plan(lines.all.iter().map(|l| l.0.as_str()), &w.d2, screen, k);
            // a picture that cannot be drawn is one subtitle less
            let _ = w.show(&draws, area);
        }
    }
}

/// The one with the window the user works with, without the taskbar; and its scaling.
fn display() -> ([f32; 4], f32) {
    let mut i = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = unsafe { GetMonitorInfoW(MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY), &mut i) };
    let r = i.rcWork;
    ([r.left, r.top, r.right, r.bottom].map(|v| v as f32), scaling(((r.left + r.right) / 2, (r.top + r.bottom) / 2)))
}

/// Where everything goes on the desktop. The newest one is at the bottom.
fn plan<'a>(lines: impl DoubleEndedIterator<Item = &'a str>, m: &impl Measure, [x0, y0, x1, y1]: [f32; 4], k: f32) -> (Vec<Draw>, Rf) {
    let (font, pad, mid) = (FONT * k, (PAD.0 * k, PAD.1 * k), (x0 + x1) / 2.0);
    let (mut draws, mut bottom) = (vec![], y1 - EDGE * k);
    let mut all = [mid, bottom, mid, bottom];
    for text in lines.rev() {
        let most = (x1 - x0) * WIDE - 2.0 * pad.0;
        let (w, h) = m.text(text, font, most);
        let (w, top) = (w.min(most) + 2.0 * pad.0, bottom - h - 2.0 * pad.1);
        // what would be above the display is of no use to anybody
        if top < y0 && !draws.is_empty() {
            break;
        }
        let area = [mid - w / 2.0, top, mid + w / 2.0, bottom];
        draws.push(Draw::Text { area, text: text.into(), font, pad, center: true, color: WHITE, plate: Some(PLATE), alpha: 1.0 });
        all = [all[0].min(area[0]), top, all[2].max(area[2]), all[3]];
        bottom = top - APART * k;
    }
    (draws, all)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character as wide as the letters are high.
    struct Even;

    impl Measure for Even {
        fn text(&self, text: &str, font: f32, max_w: f32) -> (f32, f32) {
            let w = text.chars().count() as f32 * font;
            (w.min(max_w), (w / max_w).ceil().max(1.0) * font * 1.4)
        }
    }

    #[test]
    fn the_newest_line_is_at_the_bottom_and_all_of_them_on_the_display() {
        for (screen, k) in [([0.0, 0.0, 1920.0, 1040.0], 1.0), ([-2560.0, 200.0, 0.0, 1600.0], 1.5)] {
            let long = "很长的一句话".repeat(20);
            let (draws, all) = plan(["第一句", &long, "第三句"].into_iter(), &Even, screen, k);
            let areas: Vec<(Rf, &str)> = draws.iter().map(|d| if let Draw::Text { area, text, .. } = d { (*area, text.as_str()) } else { panic!() }).collect();
            assert_eq!((areas[0].1, areas[2].1), ("第三句", "第一句"));
            assert!(areas.windows(2).all(|w| w[1].0[3] < w[0].0[1]), "none covers another: {areas:?}");
            for (a, _) in &areas {
                assert!(a[0] >= all[0] && a[1] >= all[1] && a[2] <= all[2] && a[3] <= all[3], "{a:?} {all:?}");
                assert!(((a[0] + a[2]) / 2.0 - (screen[0] + screen[2]) / 2.0).abs() < 0.5);
            }
            assert!(all[0] >= screen[0] && all[1] >= screen[1] && all[2] <= screen[2] && all[3] < screen[3] && all[2] - all[0] <= (screen[2] - screen[0]) * WIDE + 1.0, "{all:?}");
            assert!(plan([].into_iter(), &Even, screen, k).0.is_empty());
        }
    }

    /// Two lines on something light and something dark, to look at: target/subtitles.png
    #[test]
    #[ignore]
    fn subtitles_as_a_picture() {
        let mut d = crate::annotate_window::D2::new().unwrap();
        let lines = ["这个项目的第一步是把声音录下来，然后按停顿切成一句一句", "Then every sentence is written down, and here it is."];
        let (draws, area) = plan(lines.into_iter(), &d, [0.0, 0.0, 1280.0, 300.0], 1.0);
        let mut under: Vec<u8> = (0..300 * 1280).flat_map(|i| if i % 1280 < 640 { [240, 240, 240, 255] } else { [30, 30, 30, 255] }).collect();
        d.layer(&draws, area).unwrap().onto(&mut under, 1280, (0, 0));
        under.as_chunks_mut::<4>().0.iter_mut().for_each(|p| *p = [p[2], p[1], p[0], 255]);
        image::save_buffer("target/subtitles.png", &under, 1280, 300, image::ColorType::Rgba8).unwrap();
    }

    #[test]
    fn a_line_goes_when_it_has_been_read_or_when_there_are_newer_ones() {
        let (now, s) = (Instant::now(), Duration::from_secs);
        let mut l = Lines { most: 2, all: VecDeque::new() };
        let seen = |l: &Lines| l.all.iter().map(|x| x.0.clone()).collect::<Vec<_>>().join(" ");
        for (n, w) in ["a", "b", "c"].into_iter().enumerate() {
            l.add(w.into(), now + s(n as u64));
        }
        assert_eq!(seen(&l), "b c");
        assert_eq!(l.next(now + s(2)), s(3));
        assert!(!l.go(now + s(4)) && l.go(now + s(5)));
        assert_eq!(seen(&l), "c");
        assert!(l.go(now + s(6)) && l.next(now) == Duration::MAX);
        assert!(stays(&"字".repeat(500)) == s(10) && stays("好") == s(4));
    }
}
