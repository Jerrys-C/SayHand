//! What the computer plays, as 40 ms chunks of 24 kHz mono PCM16, each with the time it is from.
//! It is a loopback of the default output device. Unlike a microphone that one delivers nothing at all while nothing is played, so silence is
//! no reason to open it again, and samples alone do not tell the time.
//!
//! This is a part of `captions`, and nothing in here can be seen from anywhere else: whoever works the mouse and the keyboard has no way to get
//! at it, neither by intention nor by mistake.
use crate::audio::{self, CHUNK, Chunker, RATE};
use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// So many chunks may wait for whoever listens, 30 s of them. That only happens if the computer hardly gets to do anything.
const WAITING: usize = 750;
/// Something is missing if the next sound is so much later than the last one ended. Less than that is the clock of the device.
const GAP: Duration = Duration::from_millis(80);
/// Of a silence only so much is passed on. What was said before it ends, and the rest only moves the time.
const SILENCE: Duration = Duration::from_secs(1);
/// After so much of it the gate is sure that somebody has paused.
const CLOSES: Duration = Duration::from_millis(400);
/// Nothing has come for so long: nothing is being played. What is only late has come by then.
const LATE: Duration = Duration::from_millis(300);
/// No device takes longer than this from capturing to telling.
const SLOWEST: Duration = Duration::from_secs(1);

/// 40 ms of what the computer plays. There is no way from this to what the user says: it has a type of its own, and nothing turns it into another.
pub(super) struct SystemSound {
    from: Duration,
    samples: Vec<i16>,
}

impl SystemSound {
    #[cfg(test)]
    pub(super) fn new(from: Duration, samples: Vec<i16>) -> Self {
        Self { from, samples }
    }

    pub(super) fn samples(&self) -> &[i16] {
        &self.samples
    }

    /// When it ended, since the beginning.
    pub(super) fn until(&self) -> Duration {
        self.from + length(self.samples.len(), RATE)
    }
}

pub(super) fn length(samples: usize, rate: u32) -> Duration {
    Duration::from_nanos(samples as u64 * 1_000_000_000 / rate as u64)
}

#[derive(Clone)]
pub enum Source {
    /// What the default output device plays, whichever that is at the moment.
    Speakers,
    /// A recording in its place, for trying it out.
    Wav(PathBuf),
}

pub(super) enum Heard {
    Sound(SystemSound),
    /// The device that is listened to from now on.
    Opened(String),
    /// It is gone, and it is being opened again.
    Lost(String),
    /// The recording is over.
    Ended,
}

/// Listens as long as this exists.
#[cfg_attr(test, derive(Default))]
pub(super) struct Loopback(Arc<AtomicBool>);

impl Drop for Loopback {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Left and right, and the one in the middle, where films have the voices. With the average of all of them a voice would get lost among the
/// many speakers that nothing comes from.
fn mono(d: &[f32], channels: usize) -> impl Iterator<Item = f32> {
    d.chunks_exact(channels.max(1)).map(move |f| match channels {
        0 | 1 => f[0],
        2..=4 => (f[0] + f[1]) / 2.0,
        _ => (f[0] + f[1]) / 2.0 + f[2] * std::f32::consts::FRAC_1_SQRT_2,
    })
}

/// Puts the sound and the silence between it on one line of time.
struct Track {
    chunker: Chunker,
    rate: u32,
    channels: usize,
    /// Up to where everything is known.
    end: Duration,
    /// So much silence was passed on since the last sound.
    silent: Duration,
    /// Samples at `RATE` that are not a whole chunk yet.
    rest: usize,
}

impl Track {
    fn new(rate: u32, channels: usize, end: Duration) -> Self {
        Self { chunker: Chunker::new(rate, 1), rate, channels, end, silent: Duration::ZERO, rest: 0 }
    }

    /// `end`: when the last of these samples was played.
    fn feed(&mut self, mono: impl Iterator<Item = f32>, end: Duration, out: &mut impl FnMut(SystemSound)) {
        let mut all = vec![];
        self.chunker.feed(mono, |c| all.push(c));
        self.end = end;
        self.rest = self.chunker.waiting();
        let after = |chunks: usize| length(chunks * CHUNK + self.rest, RATE);
        let n = all.len();
        for (i, samples) in all.into_iter().enumerate() {
            out(SystemSound { from: end.saturating_sub(after(n - i)), samples });
        }
    }

    fn silence(&mut self, long: Duration, out: &mut impl FnMut(SystemSound)) {
        let long = long.min(SILENCE.saturating_sub(self.silent));
        let n = (long.as_secs_f64() * self.rate as f64) as usize;
        if n > 0 {
            self.silent += long;
            self.feed(std::iter::repeat_n(0.0, n), self.end + long, out);
        }
    }

    /// This was played from `at` on.
    fn hear(&mut self, at: Duration, data: &[f32], out: &mut impl FnMut(SystemSound)) {
        if at > self.end + GAP {
            self.silence(at - self.end, out);
        }
        self.silent = Duration::ZERO;
        let long = length(data.len() / self.channels.max(1), self.rate);
        let channels = self.channels;
        // what the device says counts, whatever its samples add up to: after hours the two would be far apart
        self.feed(mono(data, channels), at + long, out);
    }

    /// Nothing has come up to now.
    fn wait(&mut self, now: Duration, out: &mut impl FnMut(SystemSound)) {
        let known = now.saturating_sub(LATE);
        if known > self.end {
            self.silence(known - self.end, out);
        }
    }
}

enum Raw {
    /// When the first of these samples was played.
    Data(Instant, Vec<f32>),
    Err(cpal::Error),
}

struct Speaker {
    name: String,
    rate: u32,
    channels: usize,
}

fn open(tx: Sender<Raw>) -> Result<(cpal::Stream, Speaker)> {
    let dev = cpal::default_host().default_output_device().context("没有可用的扬声器")?;
    // an output device has no format for listening, but the one it plays is the one it can be listened to in
    let cfg = dev.default_output_config().context("扬声器不可用")?;
    let name = dev.description().map_or_else(|_| dev.to_string(), |d| d.name().to_string());
    let tx2 = tx.clone();
    let data = move |d: Vec<f32>, at: cpal::InputStreamTimestamp| {
        let ago = at.callback.saturating_duration_since(at.capture);
        let now = Instant::now();
        // the clocks of the device and of this computer need not have begun at the same time, only the difference counts
        let _ = tx.send(Raw::Data(if ago < SLOWEST { now.checked_sub(ago).unwrap_or(now) } else { now }, d));
    };
    let stream = audio::stream(&dev, &cfg, data, move |e| drop(tx2.send(Raw::Err(e)))).context("无法录制扬声器播放的声音")?;
    Ok((stream, Speaker { name, rate: cfg.sample_rate(), channels: cfg.channels() as usize }))
}

/// Until `stop`. Only if it cannot be opened at the very beginning it ends by itself; later on it is tried again and again. `t0`: the beginning
/// of all times.
fn listen<S>(mut open: impl FnMut(Sender<Raw>) -> Result<(S, Speaker)>, t0: Instant, out: &mpsc::Sender<Heard>, stop: &AtomicBool, first: Sender<Result<()>>) {
    let (mut first, mut pause) = (Some(first), Duration::from_millis(100));
    // who does not get it finds out by the times of what comes next
    let mut pass = |s: SystemSound| drop(out.try_send(Heard::Sound(s)));
    while !stop.load(Ordering::Relaxed) {
        let (tx, raw) = channel();
        let why = match open(tx) {
            Ok((_stream, speaker)) => {
                let mut track = Track::new(speaker.rate, speaker.channels, t0.elapsed());
                let _ = out.try_send(Heard::Opened(speaker.name));
                if let Some(f) = first.take() {
                    let _ = f.send(Ok(()));
                }
                match follow(&mut track, &raw, t0, &mut pass, stop) {
                    Some((why, well)) => {
                        if well {
                            pause = Duration::from_millis(100);
                        }
                        // what was said until then is over
                        track.silence(CLOSES, &mut pass);
                        why
                    }
                    None => return,
                }
            }
            Err(e) => match first.take() {
                Some(f) => return drop(f.send(Err(e))),
                None => format!("{e:#}"),
            },
        };
        let _ = out.try_send(Heard::Lost(why));
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_secs(2));
    }
}

/// None: nobody wants it any more. Otherwise why it has ended, and whether anything had come by then.
fn follow(track: &mut Track, raw: &Receiver<Raw>, t0: Instant, pass: &mut impl FnMut(SystemSound), stop: &AtomicBool) -> Option<(String, bool)> {
    let mut well = false;
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        match raw.recv_timeout(Duration::from_millis(50)) {
            Ok(Raw::Data(at, d)) => {
                well = true;
                track.hear(at.saturating_duration_since(t0), &d, pass);
            }
            Ok(Raw::Err(e)) => match e.kind() {
                // it goes on after these
                cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied => {}
                _ => return Some((e.to_string(), well)),
            },
            Err(RecvTimeoutError::Timeout) => track.wait(t0.elapsed(), pass),
            Err(RecvTimeoutError::Disconnected) => return Some(("采集线程退出".into(), well)),
        }
    }
}

/// `t0`: the times of all sounds are counted from here on.
pub(super) fn start(src: &Source, t0: Instant) -> Result<(Loopback, mpsc::Receiver<Heard>)> {
    let (stop, (tx, rx)) = (Arc::new(AtomicBool::new(false)), mpsc::channel(WAITING));
    let over = stop.clone();
    match src {
        Source::Speakers => {
            let (first_tx, first) = channel();
            // the stream is opened, kept and closed on its own thread
            std::thread::spawn(move || listen(open, t0, &tx, &over, first_tx));
            first.recv().context("采集线程退出")??;
        }
        Source::Wav(p) => {
            let chunks = audio::read_wav(p)?;
            std::thread::spawn(move || {
                for (i, samples) in chunks.into_iter().enumerate() {
                    let from = length(i * CHUNK, RATE);
                    std::thread::sleep((t0 + from + length(CHUNK, RATE)).saturating_duration_since(Instant::now()));
                    if over.load(Ordering::Relaxed) || tx.blocking_send(Heard::Sound(SystemSound { from, samples })).is_err() {
                        return;
                    }
                }
                let _ = tx.blocking_send(Heard::Ended);
            });
        }
    }
    Ok((Loopback(stop), rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn a_voice_does_not_get_lost_among_many_speakers() {
        let one = |d: &[f32], n| mono(d, n).collect::<Vec<_>>();
        assert_eq!(one(&[0.5, -0.5], 1), [0.5, -0.5]);
        assert_eq!(one(&[0.4, 0.6, 0.2, 0.2], 2), [0.5, 0.2]);
        // music from the left and the right of eight, and a voice from the middle
        assert_eq!(one(&[0.5, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], 8), [0.5]);
        assert!((one(&[0.0, 0.0, 0.5, 0.0, 0.0, 0.0], 6)[0] - 0.354).abs() < 0.001);
        assert!(one(&[], 2).is_empty() && one(&[0.1], 2).is_empty());
    }

    /// Feeds 10 ms at a time, as Windows does. `(from, to)`: when something was played, in ms.
    fn played(rate: u32, parts: &[(u64, u64)]) -> Vec<(Duration, f32)> {
        let (mut t, mut out) = (Track::new(rate, 2, Duration::ZERO), vec![]);
        for &(from, to) in parts {
            for at in (from..to).step_by(10) {
                // somebody looks at the clock all the time
                t.wait(MS(at), &mut |s| out.push((s.from, audio::peak(&s.samples))));
                t.hear(MS(at), &vec![0.5; rate as usize / 100 * 2], &mut |s| out.push((s.from, audio::peak(&s.samples))));
            }
        }
        out
    }

    #[test]
    fn silence_that_is_never_delivered_still_takes_its_time() {
        for rate in [48000, 44100, 24000] {
            let all = played(rate, &[(0, 2000), (12_000, 13_000)]);
            assert!(all.windows(2).all(|w| w[1].0 > w[0].0), "{rate}: time never goes back");
            let loud: Vec<Duration> = all.iter().filter(|c| c.1 > 0.3).map(|c| c.0).collect();
            let again = loud.iter().find(|t| **t > MS(2100)).unwrap();
            assert!(again.abs_diff(MS(12_000)) < MS(60), "{rate}: {again:?}");
            let silent = all.iter().filter(|c| c.1 < 0.1 && c.0 > MS(1900) && c.0 < MS(12_100)).count();
            assert!((24..=27).contains(&silent), "{rate}: a second of it is enough: {silent}");
        }
    }

    #[test]
    fn what_was_said_ends_although_nothing_comes_after_it() {
        let (mut t, mut out) = (Track::new(48000, 2, Duration::ZERO), vec![]);
        t.hear(MS(0), &vec![0.5; 9600 * 2], &mut |s| out.push(s.from));
        assert_eq!(out.len(), 4);
        for now in (200..5000).step_by(50) {
            t.wait(MS(now), &mut |s| out.push(s.from));
        }
        assert!((28..=30).contains(&out.len()), "{}", out.len());
        // what was only late is not pushed aside
        let (mut t, mut out) = (Track::new(48000, 1, Duration::ZERO), vec![]);
        t.hear(MS(0), &vec![0.5; 4800], &mut |s| out.push(audio::peak(&s.samples)));
        t.wait(MS(390), &mut |s| out.push(audio::peak(&s.samples)));
        t.hear(MS(100), &vec![0.5; 4800 * 3], &mut |s| out.push(audio::peak(&s.samples)));
        assert!(out.len() >= 9 && out.iter().all(|p| *p > 0.4), "{out:?}");
    }

    #[test]
    fn a_clock_that_is_wrong_does_not_move_the_time() {
        // two minutes of a device that is wrong by 2 in a thousand, either way: more than another one gets wrong in half an hour
        for off in [1.002, 0.998] {
            let (mut t, mut last) = (Track::new(24000, 1, Duration::ZERO), Duration::ZERO);
            let (sound, mut n) = (vec![0.5; 240], 0);
            for i in 0..12_000u64 {
                t.hear(Duration::from_secs_f64(i as f64 * 0.01 * off), &sound, &mut |s| (last, n) = (s.until(), n + 1));
            }
            assert!(last.abs_diff(Duration::from_secs_f64(120.0 * off)) < MS(45), "{last:?}");
            assert!((2990..=3000).contains(&n), "nothing was put in between: {n}");
        }
    }

    /// A device that plays the next script each time it is opened.
    fn play(scripts: Vec<fn(&Sender<Raw>)>, ms: u64) -> (Vec<&'static str>, Result<()>) {
        let ((tx, mut rx), (first, up)) = (mpsc::channel(WAITING), channel());
        let (stop, mut scripts) = (AtomicBool::new(false), scripts.into_iter());
        let open = |raw: Sender<Raw>| {
            scripts.next().context("gone")?(&raw);
            // the returned value is the stream: it keeps the callbacks alive
            Ok((raw, Speaker { name: "fake".into(), rate: 48000, channels: 2 }))
        };
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(MS(ms));
                stop.store(true, Ordering::Relaxed);
            });
            listen(open, Instant::now(), &tx, &stop, first);
        });
        let mut seen = vec![];
        while let Ok(h) = rx.try_recv() {
            let is = match h {
                Heard::Sound(s) if audio::peak(s.samples()) > 0.0 => "sound",
                Heard::Sound(_) => "silence",
                Heard::Opened(_) => "opened",
                Heard::Lost(_) => "lost",
                Heard::Ended => "ended",
            };
            if seen.last() != Some(&is) {
                seen.push(is);
            }
        }
        (seen, up.recv().unwrap())
    }

    fn sound(tx: &Sender<Raw>) {
        tx.send(Raw::Data(Instant::now(), vec![0.1; 9600])).unwrap();
    }

    fn fail(tx: &Sender<Raw>, k: cpal::ErrorKind) {
        tx.send(Raw::Err(k.into())).unwrap();
    }

    #[test]
    fn silence_and_a_hitch_are_no_reason_to_open_it_again() {
        let (seen, up) = play(vec![|tx| {
            // cpal may say so of the very first sound
            fail(tx, cpal::ErrorKind::Xrun);
            sound(tx);
        }], 2700);
        assert!(up.is_ok());
        assert_eq!(seen, ["opened", "sound", "silence"], "a microphone would have been given up after two seconds");
    }

    #[test]
    fn another_default_device_is_followed() {
        let (seen, _) = play(vec![
            |tx| {
                sound(tx);
                fail(tx, cpal::ErrorKind::StreamInvalidated);
            },
            sound,
        ], 700);
        assert_eq!(seen, ["opened", "sound", "silence", "lost", "opened", "sound", "silence"]);
        // there is none at all: that is said once, and nobody goes on trying
        let (seen, up) = play(vec![], 100);
        assert!(seen.is_empty() && up.is_err());
    }
}
