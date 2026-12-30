//! While the user holds the key and talks, what else the computer plays gets quieter, so that the microphone hears them and not the video.
//!
//! Windows does that by itself during a call: as long as somebody plays on the device for calls, all others are turned down, by as much as the
//! user has chosen (Sound settings, Communications: by 80 % unless they have changed it, and not at all if they do not want that). So this only
//! opens such a stream and plays silence on it. The volume of nobody else is touched here. That matters when something goes wrong: a volume that
//! was set stays as it is after a crash, but a stream is gone with its program, and then Windows turns the others up again.
use anyhow::{Context, Result};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;

/// So much silence is handed over at a time at most, and it is looked after twice as often.
const AHEAD: Duration = Duration::from_millis(200);

/// The others are quieter as long as this exists.
pub struct Hush(#[allow(dead_code)] Sender<()>);

impl Hush {
    /// Takes no time: the stream is opened on a thread of its own. If that does not work, everything is as loud as before, and that is all.
    pub fn begin() -> Self {
        let (tx, over) = channel();
        std::thread::spawn(move || {
            if let Err(e) = quiet(&over) {
                crate::say!("说话时没有压低其他声音：{e:#}");
            }
        });
        Self(tx)
    }
}

/// Until the other end of `over` is gone.
fn quiet(over: &Receiver<()>) -> Result<()> {
    // never taken back: the thread ends with this
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let all: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.context("MMDeviceEnumerator")?;
    let (plays, calls) = unsafe { (all.GetDefaultAudioEndpoint(eRender, eMultimedia).context("没有可用的扬声器")?, all.GetDefaultAudioEndpoint(eRender, eCommunications).context("没有可用的扬声器")?) };
    if !worth(shape(&plays), shape(&calls)) {
        return Ok(());
    }
    let client: IAudioClient2 = unsafe { calls.Activate(CLSCTX_ALL, None) }.context("IAudioClient2")?;
    let what = AudioClientProperties { cbSize: size_of::<AudioClientProperties>() as u32, eCategory: AudioCategory_Communications, ..Default::default() };
    unsafe {
        client.SetClientProperties(&what).context("SetClientProperties")?;
        let format = client.GetMixFormat().context("GetMixFormat")?;
        let open = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, AHEAD.as_nanos() as i64 / 100, 0, format, None);
        CoTaskMemFree(Some(format.cast()));
        open.context("Initialize")?;
        let room = client.GetBufferSize()?;
        let out: IAudioRenderClient = client.GetService()?;
        let fill = || -> Result<()> {
            let free = room - client.GetCurrentPadding()?;
            out.GetBuffer(free)?;
            Ok(out.ReleaseBuffer(free, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?)
        };
        fill()?;
        client.Start()?;
        while let Err(RecvTimeoutError::Timeout) = over.recv_timeout(AHEAD / 2) {
            fill()?;
        }
        let _ = client.Stop();
    }
    Ok(())
}

fn shape(dev: &IMMDevice) -> Option<EndpointFormFactor> {
    let v = unsafe { dev.OpenPropertyStore(STGM_READ).ok()?.GetValue(&PKEY_AudioEndpoint_FormFactor).ok()? };
    u32::try_from(&v).ok().map(|n| EndpointFormFactor(n as i32))
}

/// `plays`: where the video is to be heard; `calls`: where the stream would be opened.
fn worth(plays: Option<EndpointFormFactor>, calls: Option<EndpointFormFactor>) -> bool {
    let ear = |f: Option<EndpointFormFactor>| f.is_some_and(|f| [Headphones, Headset, Handset].contains(&f));
    // what is played right into the ear does not get into the microphone. And a headset without a cord would change to its mode for calls, in
    // which everything sounds like a telephone, for every single sentence.
    !ear(plays) && !ear(calls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_is_turned_down_who_is_not_in_the_microphone() {
        for loud in [Some(Speakers), Some(DigitalAudioDisplayDevice), Some(LineLevel), Some(UnknownFormFactor), None] {
            assert!(worth(loud, Some(Speakers)), "{loud:?}");
            for calls in [Headset, Handset, Headphones] {
                assert!(!worth(loud, Some(calls)), "it would begin a call on it");
            }
        }
        for ear in [Headphones, Headset] {
            assert!(!worth(Some(ear), Some(Speakers)));
        }
    }

    /// Without any device, too, it only says so.
    #[test]
    fn it_ends_as_soon_as_nobody_wants_it_any_more() {
        let (tx, over) = channel();
        let (done_tx, done) = channel();
        std::thread::spawn(move || drop(done_tx.send(quiet(&over).map_err(|e| format!("{e:#}")))));
        std::thread::sleep(Duration::from_millis(500));
        drop(tx);
        println!("{:?}", done.recv_timeout(Duration::from_secs(5)).expect("it ends"));
    }
}
