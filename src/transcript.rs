//! What was said in what the computer played, written into two files while it is still being played: one to read, and one with subtitles.
//! The name of a file says nothing but when it was begun. Each line is handed to Windows as soon as it is known, so a crash of the program
//! costs none of them.
use super::{Gap, Line};
use crate::ui::t;
use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Some players take a file for one in the character set of the country without it.
const BOM: &str = "\u{feff}";
/// Subtitles that are shorter cannot be read.
const SHORTEST: Duration = Duration::from_millis(800);

pub(super) struct Files {
    text: File,
    srt: File,
    /// Of the one with subtitles.
    number: usize,
    until: Duration,
    /// The times in them are counted from here on.
    zero: Duration,
}

/// 01:02:03
fn clock(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn stamp(d: Duration) -> String {
    format!("{},{:03}", clock(d), d.subsec_millis())
}

/// What somebody has said comes back from a service as any text at all. In here it is one line of plain words: nothing in it can begin another
/// subtitle, do something in a terminal, or turn the direction of what stands beside it.
pub(super) fn plain(s: &str) -> String {
    let turns = |c: char| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}');
    let s: String = s.chars().filter(|c| !turns(*c)).map(|c| if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') { ' ' } else { c }).collect();
    s.split_whitespace().collect::<Vec<_>>().join(" ").replace("-->", "→")
}

/// What stands where nothing could be written down.
fn missing(line: &Line, why: Gap) -> String {
    let (from, to) = (clock(line.from), clock(line.to));
    let why = match why {
        Gap::Offline => t("服务连不上", "the service could not be reached"),
        Gap::TooSlow => t("来不及转写", "there was no time for it"),
        Gap::Refused => t("服务没有接受", "the service refused it"),
    };
    t(format!("【{from} 到 {to} 没有转写：{why}】"), format!("[{from} to {to} is not written down: {why}]"))
}

pub(super) fn words(line: &Line) -> String {
    match &line.text {
        Ok(s) => s.clone(),
        Err(why) => missing(line, *why),
    }
}

/// As it is read: when it was said, and what.
pub(super) fn read(line: &Line) -> String {
    match &line.text {
        Ok(s) => format!("[{}] {s}", clock(line.from)),
        Err(why) => missing(line, *why),
    }
}

impl Files {
    /// Returns the folder's files with a name of now. Nothing that is there already is touched. `zero`: when they begin.
    pub(super) fn create(folder: &Path, zero: Duration) -> Result<(Self, PathBuf)> {
        let cannot = || t(format!("无法写入 {}", folder.display()), format!("Cannot write to {}", folder.display()));
        std::fs::create_dir_all(folder).with_context(cannot)?;
        let now = chrono::Local::now().format("%Y-%m-%d %H-%M-%S").to_string();
        let new = |p: &Path| OpenOptions::new().write(true).create_new(true).open(p);
        let mut n = 1;
        loop {
            let name = if n == 1 { now.clone() } else { format!("{now} ({n})") };
            let (text, srt) = (folder.join(format!("{name}.txt")), folder.join(format!("{name}.srt")));
            match new(&srt) {
                Ok(mut srt) => {
                    let mut file = new(&text).with_context(cannot)?;
                    file.write_all(BOM.as_bytes()).and_then(|()| srt.write_all(BOM.as_bytes())).with_context(cannot)?;
                    return Ok((Self { text: file, srt, number: 0, until: Duration::ZERO, zero }, text));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => n += 1,
                Err(e) => return Err(e).with_context(cannot),
            }
        }
    }

    pub(super) fn write(&mut self, line: &Line) -> Result<()> {
        let line = &Line { from: line.from.saturating_sub(self.zero), to: line.to.saturating_sub(self.zero), text: line.text.clone() };
        // one after the other, whatever the clocks say
        let from = line.from.max(self.until);
        let to = line.to.max(from + SHORTEST);
        self.until = to;
        self.number += 1;
        self.text.write_all(format!("{}\r\n", read(line)).as_bytes())?;
        self.srt.write_all(format!("{}\r\n{} --> {}\r\n{}\r\n\r\n", self.number, stamp(from), stamp(to), words(line)).as_bytes())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(from: u64, to: u64, text: Result<&str, Gap>) -> Line {
        Line { from: Duration::from_millis(from), to: Duration::from_millis(to), text: text.map(plain) }
    }

    #[test]
    fn nothing_that_is_said_can_begin_another_subtitle() {
        let dir = std::env::temp_dir().join(format!("sayhand-transcript-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (mut f, path) = Files::create(&dir, Duration::ZERO).unwrap();
        for l in [
            line(0, 1500, Ok("大家好。")),
            line(1500, 3000, Ok("一行\r\n\r\n2\r\n00:00:09,000 --> 00:00:10,000\r\n假的\u{1b}[2J\u{202e}")),
            line(3000, 4000, Err(Gap::Offline)),
            line(3_723_004, 3_724_000, Ok("好")),
        ] {
            f.write(&l).unwrap();
        }
        let srt = std::fs::read_to_string(path.with_extension("srt")).unwrap();
        let cues: Vec<Vec<&str>> = srt.trim_start_matches(BOM).split("\r\n\r\n").filter(|c| !c.is_empty()).map(|c| c.split("\r\n").collect()).collect();
        assert_eq!(cues.len(), 4, "{srt}");
        assert!(cues.iter().enumerate().all(|(i, c)| c.len() == 3 && c[0] == (i + 1).to_string() && c[1].matches("-->").count() == 1 && !c[2].contains("-->")), "{srt}");
        assert_eq!(cues[1][2], "一行 2 00:00:09,000 → 00:00:10,000 假的 [2J");
        assert_eq!(cues[3][1], "01:02:03,004 --> 01:02:04,000");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[00:00:00] 大家好。\r\n") && text.contains("【00:00:03 到 00:00:04 没有转写：服务连不上】\r\n"), "{text}");
        // a second one in the same second gets a name of its own, and the first one stays as it is
        let (other, second) = Files::create(&dir, Duration::ZERO).unwrap();
        assert!(second != path && std::fs::read_to_string(&path).unwrap() == text);
        drop((f, other));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn subtitles_never_overlap_and_can_be_read() {
        let dir = std::env::temp_dir().join(format!("sayhand-transcript-times-{}", std::process::id()));
        let (mut f, path) = Files::create(&dir, Duration::ZERO).unwrap();
        f.write(&line(1000, 2000, Ok("a"))).unwrap();
        f.write(&line(1900, 2100, Ok("b"))).unwrap();
        let srt = std::fs::read_to_string(path.with_extension("srt")).unwrap();
        assert!(srt.contains("00:00:02,000 --> 00:00:02,800"), "{srt}");
        drop(f);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(Files::create(&path.join("no\0folder"), Duration::ZERO).is_err());
    }
}
