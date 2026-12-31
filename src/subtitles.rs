//! The switch for subtitles and transcripts in the menus, the ears of the model, and how they get along with the microphone.
//!
//! There is one recording for all of them, and one bill. The user switches the first two on and off; the model asks for its own when it wants
//! to know what is being played, and nobody notices that less: the mark on the ball is the same, and pressing it ends everything.
//!
//! The user talks to us and a video plays at the same time. What each of them says takes its own way: the microphone to whoever works, the
//! sound of the computer to `captions`, and what comes here from there is `News` without words. What is left to do is this:
//! - The microphone hears the loudspeakers, too. So as long as the user talks, everything else gets quieter, see `hush`.
//! - Their words come first: meanwhile captions ask for one thing at a time only.
//! - Whoever listens all the time would take the video for the user. So for as long as this goes on the user holds the key.
//! - To stop a task does not stop the subtitles, and the other way round. They have a mark on the ball, and that ends them.
use crate::app::App;
use crate::captions::{Captions, End, How, News, Source, Want};
use crate::config::Config;
use crate::hush::Hush;
use crate::input_hook::GuardEv;
use crate::ledger::Ledger;
use crate::log::Log;
use crate::overheard::{Ears, Sink, Told};
use crate::prompts::Home;
use crate::ui::t;
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// When the program ends, the last words still get so much time.
const LAST: Duration = Duration::from_secs(4);

/// What the user can switch on, one of them or both.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Which {
    Shown,
    Written,
}

/// Whether the user is talking to us, as far as the key and the microphone tell.
#[derive(Default)]
struct Floor {
    key: bool,
    mic: bool,
}

impl Floor {
    /// The key is known at once, long before the microphone is open.
    fn guard(&mut self, g: &GuardEv) {
        match g {
            GuardEv::Talk(down) => self.key = *down,
            GuardEv::NoTalk | GuardEv::Halt | GuardEv::Stop => self.key = false,
            _ => {}
        }
    }

    fn taken(&self) -> bool {
        self.key || self.mic
    }
}

#[derive(Default)]
struct State {
    shown: bool,
    written: bool,
    /// The model wants to hear it.
    model: Option<Sink>,
    /// Which of them this is: news from one that is over does not count.
    turn: u64,
    on: Option<On>,
    floor: Floor,
    hush: Option<Hush>,
    /// Nobody is listened to all the time as long as this goes on.
    held: bool,
    /// There are files.
    wrote: bool,
}

/// It goes on, or is about to.
struct On {
    /// None: whoever writes it down is still being asked.
    captions: Option<Captions>,
    cfg: Box<Config>,
}

impl State {
    fn want(&self, cfg: &Config) -> Result<Want> {
        Ok(Want { terminal: false, window: self.shown.then_some(cfg.captions.lines), folder: self.written.then(|| crate::transcripts(cfg)).transpose()?, model: self.model.clone() })
    }

    fn wanted(&self) -> bool {
        self.shown || self.written || self.model.is_some()
    }

    /// Whoever listens all the time must not take a video for the user. While only the model hears it, it leaves the microphone alone by itself:
    /// to begin the work anew for that would be to give up the very task.
    fn holds(&mut self, cfg: &Config) -> bool {
        let begins = !self.held && (self.shown || self.written) && self.model.is_none() && cfg.captions.pause_mic && cfg.always();
        self.held |= begins;
        begins
    }

    /// The user has begun to talk, or stopped.
    fn floor(&mut self) {
        let taken = self.floor.taken();
        let captions = self.on.as_ref().and_then(|o| Some((o.captions.as_ref()?, o.cfg.captions.lower_while_talking)));
        if let Some((c, _)) = captions {
            c.talking(taken);
        }
        if !taken || captions.is_none_or(|c| !c.1) {
            self.hush = None;
        } else if self.hush.is_none() {
            self.hush = Some(Hush::begin());
        }
    }

    fn over(&mut self, why: Option<&str>) {
        if let Some(m) = self.model.take() {
            m.tell(Told::Over(why.map(String::from)));
        }
        (self.on, self.hush, self.shown, self.written, self.held, self.wrote) = (None, None, false, false, false, false);
    }
}

#[derive(Default)]
pub struct Subtitles {
    state: Mutex<State>,
    /// So many of them are not done yet, also those that only finish their last words.
    at_it: AtomicUsize,
}

impl Subtitles {
    pub fn is(&self, which: Which) -> bool {
        let s = self.state.lock().unwrap();
        match which {
            Which::Shown => s.shown,
            Which::Written => s.written,
        }
    }

    /// The microphone is only open while the key is held, whatever the settings say.
    pub fn holds(&self) -> bool {
        self.state.lock().unwrap().held
    }

    pub fn guard(&self, g: &GuardEv) {
        let mut s = self.state.lock().unwrap();
        s.floor.guard(g);
        s.floor();
    }

    /// `mic`: it is open, and not only because it always is.
    pub fn mic(&self, mic: bool) {
        let mut s = self.state.lock().unwrap();
        if mic != std::mem::replace(&mut s.floor.mic, mic) {
            s.floor();
        }
    }

    /// Nobody holds a key who could let go of it: what looks after that is gone.
    pub fn nobody_talks(&self) {
        let mut s = self.state.lock().unwrap();
        s.floor = Floor::default();
        s.floor();
    }

    /// The user wants it, or does not want it any more.
    pub fn toggle(&self, app: &Arc<App>, which: Which) {
        self.change(app, |s| match which {
            Which::Shown => s.shown = !s.shown,
            Which::Written => s.written = !s.written,
        });
    }

    fn change(&self, app: &Arc<App>, what: impl FnOnce(&mut State)) {
        let mut s = self.state.lock().unwrap();
        what(&mut s);
        if !s.wanted() {
            let on = s.on.is_some();
            drop(s);
            if on {
                self.stop(app);
            }
            return;
        }
        if let Some(cfg) = s.on.as_ref().map(|o| o.cfg.clone()) {
            // while it is not there yet, what it has to do is looked at once it is
            if let Some(c) = s.on.as_ref().and_then(|o| o.captions.as_ref()) {
                match s.want(&cfg) {
                    Ok(w) => c.want(w),
                    Err(e) => app.ball.note(&format!("{e:#}")),
                }
            }
            let begins = s.holds(&cfg);
            // whoever hears of it looks in here
            drop(s);
            if begins {
                app.changed(false);
            }
            return;
        }
        let cfg = match settings(app) {
            Ok(c) => c,
            Err(e) => {
                s.over(Some("the settings cannot be read"));
                return app.ball.note(&format!("{e:#}"));
            }
        };
        if cfg.captions_by().is_none() {
            // there it says what goes to whom, and to choose somebody there is to agree to it
            s.over(Some("the user has not chosen a speech service for it yet"));
            return app.settings("captions");
        }
        s.turn += 1;
        let held = s.holds(&cfg);
        let turn = s.turn;
        s.on = Some(On { captions: None, cfg: Box::new(cfg.clone()) });
        drop(s);
        // it is on: that is to be seen before anybody is listened to
        app.hide(false);
        app.ball.recording(true);
        if held {
            app.changed(false);
        }
        let app = app.clone();
        app.runtime.clone().spawn(async move {
            if let Err(e) = begin(&app, turn, &cfg).await {
                app.subtitles.end(&app, turn, &format!("{e:#}"));
            }
        });
    }

    /// The user has pressed the mark, or sent the ball away. Nobody is listened to from now on; the last words are still written down, and one
    /// that is begun meanwhile has nothing to do with that.
    pub fn stop(&self, app: &App) {
        let turn = self.state.lock().unwrap().turn;
        self.end(app, turn, "");
    }

    /// The settings have changed. Whoever has written it down until now may not be the one the user wants any more.
    pub fn check(&self, app: &App) {
        let who = |c: &Config| c.captions_by().map(|e| (e, c.transcriber_of(e).map(|t| (t.url, t.model))));
        let was = {
            let s = self.state.lock().unwrap();
            let Some(on) = &s.on else { return };
            who(&on.cfg)
        };
        if settings(app).is_ok_and(|c| who(&c) != was) {
            self.stop(app);
        }
    }

    fn news(&self, app: &App, turn: u64, n: News) {
        {
            let s = self.state.lock().unwrap();
            if s.turn != turn || s.on.is_none() {
                return;
            }
        }
        let say = |what: String| app.ball.note(&what);
        match n {
            News::Listens(_) | News::Interrupted(false) => {}
            News::Writes(_) => self.state.lock().unwrap().wrote = true,
            News::Lost(_) => say(t("扬声器断开，正在重新连接", "The speakers are gone, trying again").into()),
            News::Nothing => say(t("一分钟没有录到声音：可能没有在播放，或播放的内容受保护", "Nothing to hear for a minute: nothing is played, or it is protected").into()),
            News::Interrupted(true) => say(t("转写服务没有回应，恢复后继续", "The speech service does not answer. It goes on once it does").into()),
            News::NotWritten(why) => {
                self.state.lock().unwrap().written = false;
                say(why);
            }
            News::NotShown(why) => {
                self.state.lock().unwrap().shown = false;
                say(why);
            }
            News::Over(end) => self.end(app, turn, &match end {
                End::Asked | End::Played | End::Useless => String::new(),
                End::Long => t("已到时间上限，停止转写。上限可在设置文件的 [captions] 里修改", "Stopped after the longest time that is set, see [captions] in the settings file").into(),
                End::Trouble(x) => t(format!("转写已停止：{}", x.text()), format!("Subtitles stopped: {}", x.text())),
                End::Crashed => t("转写部分出错，已停止", "Subtitles stopped because of an internal error").into(),
            }),
        }
    }

    /// `why`: what the user should know about it, if anything.
    fn end(&self, app: &App, turn: u64, why: &str) {
        let mut s = self.state.lock().unwrap();
        if s.turn != turn || s.on.is_none() {
            return;
        }
        let (held, wrote) = (s.held, s.wrote);
        s.over(Some(why).filter(|w| !w.is_empty()));
        drop(s);
        app.ball.recording(false);
        if !why.is_empty() {
            app.ball.note(why);
        } else if wrote {
            app.ball.note(t("文稿已保存，可从菜单打开文件夹", "The transcript is saved, the menu opens its folder"));
        }
        if held {
            app.changed(false);
        }
    }

    /// The program ends. What has been said is still written down, as far as that does not take long.
    pub fn leave(&self, app: &App) {
        self.stop(app);
        let by = std::time::Instant::now() + LAST;
        while self.at_it.load(Ordering::Relaxed) > 0 && std::time::Instant::now() < by {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

/// The ears of the model.
pub struct ForTheModel(pub Arc<App>);

impl Ears for ForTheModel {
    fn open(&self, to: Sink) {
        let said = {
            let s = self.0.subtitles.state.lock().unwrap();
            // what is to be read is written down already, and that it is read now is something new
            s.on.is_some() && s.model.is_none()
        };
        self.0.subtitles.change(&self.0, |s| s.model = Some(to));
        if said {
            self.0.ball.note(t("操作模型正在读取电脑声音的文字", "The model at work reads what the PC plays"));
        }
    }

    fn close(&self) {
        self.0.subtitles.change(&self.0, |s| s.model = None);
    }

    fn runs(&self) -> bool {
        let s = self.0.subtitles.state.lock().unwrap();
        s.on.as_ref().is_some_and(|o| o.captions.is_some()) && (s.shown || s.written)
    }
}

fn settings(app: &App) -> Result<Config> {
    let Home(folder) = app.accounts().0;
    let home = Home(folder);
    Ok(Config::load(&home.settings(), None, None)?.beside(&home.0))
}

/// Where the transcripts are, if there are any.
pub fn folder(app: &App) -> Option<PathBuf> {
    settings(app).and_then(|c| crate::transcripts(&c)).ok().filter(|f| f.is_dir())
}

async fn begin(app: &Arc<App>, turn: u64, cfg: &Config) -> Result<()> {
    let ear = cfg.captions_by().context("[captions] by")?;
    let by = crate::writer(cfg, ear, &crate::vision::client()?).await?;
    let name = by.name().to_string();
    let log = Log::start(&cfg.log)?;
    let ledger = Ledger::open(&PathBuf::from(&cfg.log.dir).join("costs.jsonl"), cfg.budget.clone(), cfg.provider.price.clone())?;
    let want = {
        let s = app.subtitles.state.lock().unwrap();
        if s.turn != turn || s.on.is_none() {
            // not wanted any more
            return Ok(());
        }
        s.want(cfg)?
    };
    if want == Want::default() {
        app.subtitles.end(app, turn, "");
        return Ok(());
    }
    let most = Some(cfg.captions.max_hours).filter(|h| *h > 0.0).map(|h| Duration::from_secs_f64(h * 3600.0));
    let (tx, mut news) = tokio::sync::mpsc::unbounded_channel();
    let how = How { source: Source::Speakers, want, most };
    // that takes a moment, and whoever holds the lock keeps the keyboard waiting
    let captions = tokio::task::block_in_place(|| Captions::start(how, by, ledger, log, move |n| drop(tx.send(n))))?;
    app.subtitles.at_it.fetch_add(1, Ordering::Relaxed);
    let told = app.clone();
    tokio::spawn(async move {
        while let Some(n) = news.recv().await {
            told.subtitles.news(&told, turn, n);
        }
        // whoever could still say something is gone
        told.subtitles.at_it.fetch_sub(1, Ordering::Relaxed);
    });
    let (held, model) = {
        let mut s = app.subtitles.state.lock().unwrap();
        if s.turn != turn {
            return Ok(());
        }
        // the user may have changed their mind meanwhile
        captions.want(s.want(cfg)?);
        let Some(on) = s.on.as_mut() else { return Ok(()) };
        on.captions = Some(captions);
        // they may be talking already
        s.floor();
        (s.held, s.model.is_some())
    };
    let sent = if model {
        t(format!("正在听电脑播放的声音：由 {name} 转写，文字交给操作模型"), format!("Listening to what this PC plays: written down by {name}, for the model at work"))
    } else {
        t(format!("正在转写电脑播放的声音，发给 {name}"), format!("What this PC plays is written down by {name}"))
    };
    app.ball.note(&if held { format!("{sent}\n{}", t("这期间按住快捷键说话", "Meanwhile, hold the key to talk")) } else { sent });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_has_the_floor_from_the_key_to_the_end_of_the_microphone() {
        let mut f = Floor::default();
        let on = |f: &mut Floor, g| {
            f.guard(&g);
            f.taken()
        };
        assert!(on(&mut f, GuardEv::Talk(true)), "before the microphone is open");
        f.mic = true;
        assert!(on(&mut f, GuardEv::Talk(false)), "the last words are still coming in");
        f.mic = false;
        assert!(!f.taken());
        for ends in [GuardEv::NoTalk, GuardEv::Halt, GuardEv::Stop] {
            assert!(on(&mut f, GuardEv::Talk(true)) && !on(&mut f, ends));
        }
        // opened with the button beside the text
        f.mic = true;
        assert!(on(&mut f, GuardEv::Confirm) && f.taken());
    }

    #[test]
    fn nothing_gets_quieter_as_long_as_nothing_is_written_down() {
        let mut s = State::default();
        s.floor.key = true;
        s.floor();
        assert!(s.hush.is_none());
    }
}
