//! Writes down what is said in what the computer plays: as subtitles, into a file, or for the model if it wants to know what a video is about.
//!
//! A video must not give orders. What is played never leaves this module, and what was said in it does so in one way only: as `Overheard`, for
//! whoever has asked for it with a `Sink`. That can be made into a quotation and into nothing else, and it keeps mouse and keyboard still, see
//! there. `News`, which goes everywhere, has no words of anybody in it. What is shown on the screen is left out of the pictures the model gets.
//!
//! While the user talks to us, this goes on but makes room: one question at a time goes to the service, so that their own words are not held up,
//! and what is left of the budget for the end of it belongs to the work.
#[path = "caption_window.rs"]
mod caption_window;
#[path = "system_audio.rs"]
mod system_audio;
#[path = "transcript.rs"]
mod transcript;

use crate::ledger::Ledger;
use crate::level_meter::SILENT;
use crate::log::Log;
use crate::overheard::{Overheard, Sink, Told};
use crate::transcriber::Transcriber;
use crate::trouble::Trouble;
use crate::voice::{Cut, Gate, LENGTH};
use crate::{audio, ui};
use anyhow::Result;
use caption_window::Window;
use serde_json::json;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use system_audio::{Heard, Loopback, length};
use tokio::sync::{mpsc, watch};
use transcript::Files;

pub use system_audio::Source;

/// So many questions at a time, and while the user is talking to us.
const AT_ONCE: usize = 3;
const MAKES_ROOM: usize = 1;
/// From this share of a limit on the rest of it is for the work.
const SHARE: f64 = 0.9;
/// So much sound may wait to be written down. Subtitles that come later than that are of no use; a file is.
const KEEP_SHOWN: Duration = Duration::from_secs(30);
const KEEP_WRITTEN: Duration = Duration::from_secs(300);
/// A service that does not answer is left alone for so long, and then for twice as long, up to the second one.
const PAUSE: Duration = Duration::from_secs(2);
const PAUSE_MOST: Duration = Duration::from_secs(30);
/// When it is over, what is on its way still gets so much time.
const LAST: Duration = Duration::from_secs(20);
const LAST_SHOWN: Duration = Duration::from_secs(3);
/// Whoever has asked for the words gets those of so much time before that, if they were written down anyway.
const RECENT: Duration = Duration::from_secs(120);
/// So long after it was played, whatever was played has arrived here.
const BEHIND: Duration = Duration::from_millis(1500);
/// If nothing at all was to be heard for so long, the user should know.
const NOTHING: Duration = Duration::from_secs(60);

/// Why there are no words for something that was said.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Gap {
    /// The service could not be reached for longer than the sound was kept.
    Offline,
    /// It answers more slowly than people speak.
    TooSlow,
    /// It answers, and does not want this.
    Refused,
}

/// What was said between two pauses. The times are counted from the beginning.
#[derive(Clone, Debug, PartialEq)]
struct Line {
    from: Duration,
    to: Duration,
    text: Result<String, Gap>,
}

/// Where the words go. That can change while it goes on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Want {
    pub terminal: bool,
    /// On the screen, so many lines at a time.
    pub window: Option<usize>,
    /// Into two new files in this folder.
    pub folder: Option<PathBuf>,
    /// To the model, which has asked for them.
    pub model: Option<Sink>,
}

impl Want {
    fn any(&self) -> bool {
        self.terminal || self.window.is_some() || self.folder.is_some() || self.model.is_some()
    }
}

pub struct How {
    pub source: Source,
    pub want: Want,
    /// It ends by itself after so long.
    pub most: Option<Duration>,
}

/// Why it is over.
#[derive(Clone, Debug, PartialEq)]
pub enum End {
    /// The user wanted it to be.
    Asked,
    /// The recording that was played instead has ended.
    Played,
    /// It has gone on for as long as it may.
    Long,
    /// What it was for does not work any more: the files cannot be written, say, and nobody would see the words anywhere else.
    Useless,
    /// Somebody has to do something about it first: a key, money, the limit the user has set.
    Trouble(Trouble),
    Crashed,
}

/// All that anybody outside gets to know. There is not a word in it of what was said.
#[derive(Clone, Debug, PartialEq)]
pub enum News {
    /// This device is listened to from now on.
    Listens(String),
    /// It is gone. It is looked for again.
    Lost(String),
    /// Nothing was to be heard since the beginning.
    Nothing,
    /// The service does not answer; or it does again.
    Interrupted(bool),
    /// This file is being written; the one with the subtitles has the same name.
    Writes(PathBuf),
    /// No files, or not any more, and why.
    NotWritten(String),
    /// No window, and why.
    NotShown(String),
    Over(End),
}

/// It goes on as long as this exists.
pub struct Captions {
    stop: watch::Sender<bool>,
    talking: watch::Sender<bool>,
    want: watch::Sender<Want>,
}

impl Captions {
    /// An error means that it has not begun. `by`: one of its own, for the one that writes down what the user says does so in turn.
    pub fn start(how: How, by: Transcriber, ledger: Ledger, log: Log, news: impl Fn(News) + Send + Sync + 'static) -> Result<Self> {
        let t0 = Instant::now();
        // what cannot work is known before anybody is listened to
        let mut out = Out { terminal: how.want.terminal, ..Default::default() };
        out.show(how.want.window)?;
        let file = out.write(how.want.folder.as_deref(), Duration::ZERO)?;
        let (loopback, sound) = system_audio::start(&how.source, t0).inspect_err(|_| {
            // nobody needs empty ones
            out.files = None;
            for f in file.iter().flat_map(|f| [f.clone(), f.with_extension("srt")]) {
                let _ = std::fs::remove_file(f);
            }
        })?;
        log.ev("captions", json!({"by": by.name(), "files": file.is_some(), "window": how.want.window.is_some()}));
        if let Some(f) = file {
            news(News::Writes(f));
        }
        out.model(how.want.model.clone());
        let news = Arc::new(news);
        let (orders, me) = Orders::new(how.want);
        let work = tokio::spawn(Desk::new(by, ledger, log.clone(), news.clone(), out, how.most, t0).work(sound, loopback, orders));
        tokio::spawn(async move {
            // whatever happens in there, only this comes to an end
            let end = work.await.unwrap_or(End::Crashed);
            log.ev("captions_over", json!({"why": format!("{end:?}"), "s": t0.elapsed().as_secs()}));
            news(News::Over(end));
        });
        Ok(me)
    }

    /// The user talks to us, or has stopped doing so.
    pub fn talking(&self, yes: bool) {
        self.talking.send_replace(yes);
    }

    /// The words are to go somewhere else from now on. Nowhere at all: that is the end of it.
    pub fn want(&self, w: Want) {
        if w.any() {
            self.want.send_replace(w);
        } else {
            self.stop();
        }
    }

    /// What is on its way is still written down. `News::Over` says when that is done.
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }
}

impl Drop for Captions {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The other end of `Captions`.
struct Orders {
    stop: watch::Receiver<bool>,
    talking: watch::Receiver<bool>,
    want: watch::Receiver<Want>,
}

impl Orders {
    fn new(want: Want) -> (Self, Captions) {
        let ((stop, a), (talking, b), (want, c)) = (watch::channel(false), watch::channel(false), watch::channel(want));
        (Self { stop: a, talking: b, want: c }, Captions { stop, talking, want })
    }
}

/// Everything the words go to.
#[derive(Default)]
struct Out {
    terminal: bool,
    window: Option<(usize, Window)>,
    files: Option<Files>,
    folder: Option<PathBuf>,
    /// What was said from then on is not for the files any more.
    until: Option<Duration>,
    model: Option<Sink>,
    /// When the times begin.
    zero: Option<Instant>,
    /// The last lines, for a model that only asks after they were said.
    recent: VecDeque<Line>,
    /// So much is known, and the model has been told that it is.
    known: Duration,
}

impl Out {
    fn show(&mut self, lines: Option<usize>) -> Result<()> {
        if self.window.as_ref().map(|w| w.0) != lines {
            self.window = None;
            self.window = lines.map(|n| Ok::<_, anyhow::Error>((n, Window::open(n)?))).transpose()?;
        }
        Ok(())
    }

    /// Returns the file to read if there is a new one. `now`: its times are counted from here on.
    fn write(&mut self, folder: Option<&Path>, now: Duration) -> Result<Option<PathBuf>> {
        if self.folder.as_deref() == folder {
            return Ok(None);
        }
        // what is on its way to the service was said before this
        (self.folder, self.until) = (None, Some(now));
        let Some(folder) = folder else { return Ok(None) };
        let (files, path) = Files::create(folder, now)?;
        (self.files, self.folder, self.until) = (Some(files), Some(folder.into()), None);
        Ok(Some(path))
    }

    /// Whoever has asked gets what is said from now on, and what was written down shortly before that.
    fn model(&mut self, to: Option<Sink>) {
        if self.model == to {
            return;
        }
        self.model = to;
        if let Some(m) = &self.model {
            self.recent.iter().for_each(|l| m.tell(self.overheard(l)));
            self.known = Duration::ZERO;
        }
    }

    fn overheard(&self, l: &Line) -> Told {
        let zero = self.zero.unwrap_or_else(Instant::now);
        let why = |g: &Gap| match g {
            Gap::Offline => "the speech service could not be reached",
            Gap::TooSlow => "the speech service was too slow",
            Gap::Refused => "the speech service did not take it",
        };
        Told::Said(Overheard::new(zero + l.from, zero + l.to, l.text.as_ref().map(Clone::clone).map_err(why)))
    }

    /// Everything until then is written down, or will never be.
    fn knows(&mut self, until: Duration) {
        let (Some(m), Some(zero)) = (&self.model, self.zero) else { return };
        if until > self.known {
            self.known = until;
            m.tell(Told::Until(zero + until));
        }
    }

    /// Somebody gets to see what comes from now on.
    fn any(&self) -> bool {
        self.terminal || self.window.is_some() || self.folder.is_some() || self.model.is_some()
    }

    /// An error: the files cannot be written any more.
    fn tell(&mut self, line: &Line) -> Result<()> {
        if self.terminal {
            ui::line(&transcript::read(line));
        }
        if let Some((_, w)) = &self.window {
            w.say(transcript::words(line));
        }
        if let Some(m) = &self.model {
            m.tell(self.overheard(line));
        }
        self.recent.push_back(line.clone());
        while self.recent.front().is_some_and(|l| l.to + RECENT < line.to) {
            self.recent.pop_front();
        }
        if self.until.is_some_and(|u| line.from >= u) {
            self.files = None;
        }
        let Some(f) = &mut self.files else { return Ok(()) };
        // what is written already stays
        f.write(line).inspect_err(|_| (self.files, self.folder) = (None, None))
    }
}

enum State {
    Waits,
    Flies,
    Done(Result<String, Gap>),
}

struct Piece {
    number: u64,
    from: Duration,
    to: Duration,
    sound: Arc<Vec<i16>>,
    state: State,
}

struct Desk<N> {
    by: Arc<Transcriber>,
    ledger: Ledger,
    log: Log,
    news: Arc<N>,
    out: Out,
    /// So much sound is kept at most: without files, and with them.
    keep: [Duration; 2],
    most: Option<Duration>,
    t0: Instant,
    /// In the order in which they were said.
    pieces: VecDeque<Piece>,
    number: u64,
    /// So many are being written down at the moment.
    flying: usize,
    /// The service does not answer: nobody asks before `until`, and if it still does not then, it is left alone for `again`.
    again: Duration,
    until: Option<Instant>,
    /// Some of it is missing. One line about all of it is enough.
    gap: Option<Line>,
    written: usize,
    gaps: usize,
    /// Something was to be heard.
    loud: bool,
    told: bool,
    /// What is listened to.
    device: Option<String>,
    /// Somebody has begun to speak and has not paused yet.
    begun: Option<Duration>,
    /// So far there was sound, or it is certain that there was none.
    until_now: Duration,
}

/// The number of a piece, and what came of it.
type Answer = (u64, Result<String, String>);

impl<N: Fn(News) + Send + Sync + 'static> Desk<N> {
    fn new(by: Transcriber, ledger: Ledger, log: Log, news: Arc<N>, mut out: Out, most: Option<Duration>, t0: Instant) -> Self {
        out.zero = Some(t0);
        Self { by: Arc::new(by), ledger, log, news, out, keep: [KEEP_SHOWN, KEEP_WRITTEN], most, t0, pieces: VecDeque::new(), number: 0, flying: 0, again: PAUSE, until: None, gap: None, written: 0, gaps: 0, loud: false, told: false, device: None, begun: None, until_now: Duration::ZERO }
    }

    async fn work(mut self, mut sound: mpsc::Receiver<Heard>, loopback: Loopback, mut o: Orders) -> End {
        let (tx, mut answers) = mpsc::unbounded_channel::<Answer>();
        let (mut gate, mut tick) = (Gate::media(), tokio::time::interval(Duration::from_millis(500)));
        let mut spoken = None;
        let end = loop {
            tokio::select! {
                h = sound.recv() => match h {
                    Some(Heard::Sound(s)) => {
                        self.loud |= audio::peak(s.samples()) > SILENT;
                        let cuts = gate.hear(s.samples());
                        self.cut(cuts, s.until(), &mut spoken);
                    }
                    Some(Heard::Opened(name)) => {
                        if let Some(m) = &self.out.model {
                            m.tell(Told::Listens(name.clone()));
                        }
                        self.device = Some(name.clone());
                        (self.news)(News::Listens(name));
                    }
                    Some(Heard::Lost(why)) => (self.news)(News::Lost(why)),
                    Some(Heard::Ended) => break End::Played,
                    None => break End::Crashed,
                },
                Some((n, words)) = answers.recv() => if let Err(x) = self.answered(n, words) { break End::Trouble(x) },
                _ = tick.tick() => {
                    let long = self.t0.elapsed();
                    if self.most.is_some_and(|m| long >= m) {
                        break End::Long;
                    }
                    if !self.loud && !self.told && long >= NOTHING {
                        self.told = true;
                        (self.news)(News::Nothing);
                    }
                }
                Ok(()) = o.talking.changed() => {}
                Ok(()) = o.want.changed() => {
                    let want = o.want.borrow_and_update().clone();
                    self.change(&want);
                }
                _ = o.stop.wait_for(|s| *s) => break End::Asked,
            }
            if let Err(x) = self.ask(*o.talking.borrow(), &tx) {
                break End::Trouble(x);
            }
            self.pass_on();
            self.knows();
            // nothing is paid for that nobody gets to see
            if !self.out.any() {
                break End::Useless;
            }
        };
        // nobody is listened to any more
        drop(loopback);
        let mut now = self.t0.elapsed();
        while let Ok(h) = sound.try_recv() {
            if let Heard::Sound(s) = h {
                now = s.until();
                let cuts = gate.hear(s.samples());
                self.cut(cuts, now, &mut spoken);
            }
        }
        self.cut(gate.end(), now, &mut spoken);
        let end = self.finish(end, answers, tx).await;
        self.log.ev("captions_lines", json!({"lines": self.written, "gaps": self.gaps}));
        end
    }

    /// How far everything is known by now. Where nothing is played, nothing comes in, and then the time that goes by is known as well.
    fn knows(&mut self) {
        let now = self.t0.elapsed().saturating_sub(BEHIND).max(self.until_now);
        let until = self.pieces.front().map(|p| p.from).into_iter().chain(self.begun).fold(now, Duration::min);
        self.out.knows(until);
    }

    /// The words go somewhere else from now on.
    fn change(&mut self, want: &Want) {
        let asked = want.model.is_some() && self.out.model != want.model;
        self.out.model(want.model.clone());
        if let (true, Some(m), Some(d)) = (asked, &want.model, &self.device) {
            m.tell(Told::Listens(d.clone()));
        }
        if let Err(e) = self.out.show(want.window) {
            (self.news)(News::NotShown(format!("{e:#}")));
        }
        match self.out.write(want.folder.as_deref(), self.t0.elapsed()) {
            Ok(Some(f)) => (self.news)(News::Writes(f)),
            Ok(None) => {}
            Err(e) => (self.news)(News::NotWritten(format!("{e:#}"))),
        }
    }

    /// What is on its way comes in, as long as somebody would still wait for it.
    async fn finish(&mut self, end: End, mut answers: mpsc::UnboundedReceiver<Answer>, tx: mpsc::UnboundedSender<Answer>) -> End {
        let last = tokio::time::sleep(if self.out.files.is_some() || self.out.terminal { LAST } else { LAST_SHOWN });
        tokio::pin!(last);
        // there is no use in asking somebody who says no
        while !matches!(end, End::Trouble(_) | End::Useless) && self.pieces.iter().any(|p| !matches!(p.state, State::Done(_))) {
            if self.ask(false, &tx).is_err() {
                break;
            }
            tokio::select! {
                Some((n, words)) = answers.recv() => if self.answered(n, words).is_err() { break },
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                _ = &mut last => break,
            }
            self.pass_on();
        }
        let why = if self.until.is_some() || matches!(end, End::Trouble(_)) { Gap::Offline } else { Gap::TooSlow };
        for p in &mut self.pieces {
            if !matches!(p.state, State::Done(_)) {
                p.state = State::Done(Err(why));
            }
        }
        self.pass_on();
        if let Some(g) = self.gap.take() {
            self.tell(g);
        }
        end
    }

    /// `until`: when the last sound the gate has heard ended. `spoken`: what may turn out to be a piece.
    fn cut(&mut self, cuts: Vec<Cut>, until: Duration, spoken: &mut Option<Piece>) {
        self.until_now = self.until_now.max(until);
        for c in cuts {
            match c {
                Cut::Try(sound, ago) => {
                    let to = until.saturating_sub(LENGTH * ago as u32);
                    let from = until.saturating_sub(length(sound.len(), audio::RATE));
                    self.number += 1;
                    *spoken = Some(Piece { number: self.number, from, to, sound: Arc::new(sound), state: State::Waits });
                }
                // whoever is talked to cannot wait that long, but a subtitle can: only what stands is paid for
                Cut::Stands => {
                    self.begun = None;
                    self.pieces.extend(spoken.take());
                }
                Cut::On => *spoken = None,
                // the first sounds of a word come before it is certain that it is one
                Cut::Begun => self.begun = Some(until.saturating_sub(Duration::from_secs(1))),
            }
        }
        let long = |p: &Piece| if matches!(p.state, State::Done(_)) { Duration::ZERO } else { p.to - p.from };
        let mut all: Duration = self.pieces.iter().map(long).sum();
        let why = if self.until.is_some() { Gap::Offline } else { Gap::TooSlow };
        let keep = self.keep[self.out.files.is_some() as usize];
        for p in &mut self.pieces {
            if all <= keep {
                break;
            }
            if let State::Waits = p.state {
                all -= long(p);
                (p.state, p.sound) = (State::Done(Err(why)), Arc::default());
            }
        }
    }

    /// As many of them as may be asked about go out. An error: the user has to do something first.
    fn ask(&mut self, talking: bool, tx: &mpsc::UnboundedSender<Answer>) -> Result<(), Trouble> {
        if self.until.is_some_and(|u| Instant::now() < u) {
            return Ok(());
        }
        // one is enough to find out whether the service is there again
        let most = if talking || self.until.is_some() { MAKES_ROOM } else { AT_ONCE };
        while self.flying < most {
            let Some(p) = self.pieces.iter_mut().find(|p| matches!(p.state, State::Waits)) else { return Ok(()) };
            if self.ledger.used(SHARE) {
                return Err(Trouble::Budget);
            }
            p.state = State::Flies;
            self.flying += 1;
            let (n, sound, by, ledger, tx) = (p.number, p.sound.clone(), self.by.clone(), self.ledger.clone(), tx.clone());
            tokio::spawn(async move { drop(tx.send((n, by.piece(&sound, &ledger).await))) });
        }
        Ok(())
    }

    /// An error: it would be the same with every other piece.
    fn answered(&mut self, n: u64, words: Result<String, String>) -> Result<(), Trouble> {
        self.flying -= 1;
        let api = self.by.api();
        let p = self.pieces.iter_mut().find(|p| p.number == n).expect("nobody else takes it away");
        let mut e = json!({"piece": n, "s": (p.to - p.from).as_secs_f64(), "after": self.t0.elapsed().saturating_sub(p.to).as_millis() as u64});
        let trouble = words.as_ref().err().map(|why| (Trouble::of(why, api), why));
        match &trouble {
            None => {}
            Some((_, why)) => e["error"] = json!(why.split([':', '：']).next().unwrap_or_default()),
        }
        if let Ok(text) = &words {
            e["text"] = self.log.private(text);
        }
        self.log.ev("caption", e);
        match trouble {
            Some((Some(x), _)) if x.lasts() => {
                p.state = State::Waits;
                return Err(x);
            }
            // it is there, but not for us at the moment
            Some((Some(_), _)) => {
                p.state = State::Waits;
                if self.until.is_none() {
                    (self.news)(News::Interrupted(true));
                }
                // of several that come back at once the first one counts
                if self.until.is_none_or(|u| Instant::now() >= u) {
                    self.until = Some(Instant::now() + self.again);
                    self.again = (self.again * 2).min(PAUSE_MOST);
                }
                return Ok(());
            }
            Some((None, _)) => p.state = State::Done(Err(Gap::Refused)),
            None => p.state = State::Done(Ok(transcript::plain(&words.unwrap_or_default()))),
        }
        p.sound = Arc::default();
        self.again = PAUSE;
        if self.until.take().is_some() {
            (self.news)(News::Interrupted(false));
        }
        Ok(())
    }

    /// What is known goes on, in the order in which it was said.
    fn pass_on(&mut self) {
        while let Some(p) = self.pieces.pop_front_if(|p| matches!(p.state, State::Done(_))) {
            let State::Done(text) = p.state else { unreachable!("just seen") };
            let line = Line { from: p.from, to: p.to, text };
            match (&line.text, &mut self.gap) {
                (Err(why), Some(Line { to, text: Err(was), .. })) if why == was => *to = line.to,
                (Err(_), _) => {
                    if let Some(g) = self.gap.replace(line) {
                        self.tell(g);
                    }
                }
                // music, or somebody who only laughs
                (Ok(t), _) if !t.contains(char::is_alphanumeric) => {}
                (Ok(_), _) => {
                    if let Some(g) = self.gap.take() {
                        self.tell(g);
                    }
                    self.tell(line);
                }
            }
        }
    }

    fn tell(&mut self, line: Line) {
        if line.text.is_ok() { self.written += 1 } else { self.gaps += 1 }
        if let Err(e) = self.out.tell(&line) {
            self.log.ev("captions_not_written", json!({"error": format!("{e:#}")}));
            (self.news)(News::NotWritten(format!("{e:#}")));
        }
    }
}

#[cfg(test)]
#[path = "captions_tests.rs"]
mod tests;
