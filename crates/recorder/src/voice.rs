//! Voice clipping with the desktop speech engine (SAPI). Unlike the WinRT recognizer, SAPI can
//! listen on a chosen recording device, such as a Voicemeeter output, not just the Windows default.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::{HANDLE, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Media::Speech::{
    ISpMMSysAudio, ISpObjectToken, ISpRecoContext, ISpRecoGrammar, ISpRecoResult, ISpRecognizer,
    SPEI_RECOGNITION, SPET_LPARAM_IS_OBJECT, SPEVENT, SPLO_STATIC, SPRAF_Active, SPRAF_TopLevel,
    SPRS_ACTIVE, SPSTATEHANDLE, SPWT_LEXICAL, SpInprocRecognizer, SpMMAudioIn, SpObjectToken,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_APP};
use windows::core::{HSTRING, Interface, PCWSTR, PWSTR, w};

use protocol::{HeardPhrase, VoicePhrase};

use crate::com::ComThread;
use crate::devices;
use crate::util::{local_time, log};

/// Posted to the main thread each time a phrase is recognised; `wParam` is the phrase's clip
/// length in seconds, or 0 for the replay length.
pub const WM_VOICE_CLIP: u32 = WM_APP + 2;

/// A phrase as matched against recognised text, with its clip length (0 = replay length).
type Phrase = (String, u32);

/// How long to wait before retrying after the engine or device failed to start.
const RESTART_DELAY: Duration = Duration::from_secs(5);
/// How often the listener checks for a stop request while waiting for speech.
const POLL_INTERVAL_MS: u32 = 200;
/// SAPI's `SP_GETWHOLEPHRASE`: start at the first element and take them all.
const WHOLE_PHRASE: u32 = u32::MAX;
/// `SPFEI_FLAGCHECK`: reserved bits SAPI requires in every event interest mask.
const EVENT_FLAG_CHECK: u64 = (1 << 30) | (1 << 33);
/// SAPI's `SP_LOW_CONFIDENCE`; normal and high confidence results are accepted.
const LOW_CONFIDENCE: i8 = -1;
/// Registry prefix of SAPI's per-device audio input tokens; the endpoint ID completes the name.
const AUDIO_INPUT_TOKENS: &str =
    r"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Speech\AudioInput\TokenEnums\MMAudioIn\";
const PHRASE_GRAMMAR: u64 = 1;
/// Free dictation runs beside the phrases so ordinary speech has somewhere to go; with only the
/// phrase grammar, the engine forces whatever it hears onto the closest phrase.
const DICTATION_GRAMMAR: u64 = 2;

/// Listens on a recording device until dropped.
pub struct VoiceTrigger {
    stop: Sender<()>,
    thread: Option<JoinHandle<()>>,
    error: Arc<Mutex<Option<String>>>,
    heard: Arc<Mutex<Option<HeardPhrase>>>,
}

impl VoiceTrigger {
    /// `device` is an endpoint ID; `None` listens on the Windows default.
    pub fn start(
        phrases: &[VoicePhrase],
        device: Option<String>,
        main_thread: u32,
    ) -> Result<Self> {
        let phrases: Vec<Phrase> = phrases
            .iter()
            .map(|p| (normalize(&p.phrase), p.seconds.unwrap_or(0)))
            .filter(|(text, _)| !text.is_empty())
            .collect();
        let (stop, receiver) = mpsc::channel();
        let error = Arc::new(Mutex::new(None));
        let heard = Arc::new(Mutex::new(None));
        let thread = {
            let error = error.clone();
            let heard = heard.clone();
            thread::Builder::new()
                .name("voice".into())
                .spawn(move || listen(phrases, device, main_thread, receiver, error, heard))?
        };
        Ok(Self {
            stop,
            thread: Some(thread),
            error,
            heard,
        })
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }

    pub fn last_heard(&self) -> Option<HeardPhrase> {
        self.heard.lock().unwrap().clone()
    }
}

impl Drop for VoiceTrigger {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Dictation punctuates what it hears ("Clip that."), so punctuation is dropped before matching.
fn normalize(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '\'' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn listen(
    phrases: Vec<Phrase>,
    device: Option<String>,
    main_thread: u32,
    stop: Receiver<()>,
    error: Arc<Mutex<Option<String>>>,
    heard: Arc<Mutex<Option<HeardPhrase>>>,
) {
    let _com = match ComThread::mta() {
        Ok(com) => com,
        Err(e) => {
            report(&error, format!("{e:#}"));
            return;
        }
    };
    loop {
        match Session::start(&phrases, device.as_deref()) {
            Ok(session) => {
                *error.lock().unwrap() = None;
                log(&format!(
                    "voice: listening on {} for {:?}",
                    session.device_name,
                    phrases.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>()
                ));
                match session.run(&phrases, main_thread, &stop, &heard) {
                    Ok(()) => return,
                    Err(e) => report(&error, format!("listening stopped: {e:#}")),
                }
            }
            Err(e) => report(&error, format!("{e:#}")),
        }
        match stop.recv_timeout(RESTART_DELAY) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

struct Session {
    // Field order matters: the grammars and context must be released before the recognizer.
    _grammar: ISpRecoGrammar,
    _dictation: ISpRecoGrammar,
    context: ISpRecoContext,
    _recognizer: ISpRecognizer,
    event: HANDLE,
    device_name: String,
}

impl Session {
    fn start(phrases: &[Phrase], device: Option<&str>) -> Result<Self> {
        let device_name = match device {
            None => "the default microphone".to_string(),
            Some(id) => devices::name_of(id)
                .ok_or_else(|| anyhow!("the chosen voice microphone isn't connected"))?,
        };
        unsafe {
            let recognizer: ISpRecognizer = CoCreateInstance(&SpInprocRecognizer, None, CLSCTX_ALL)
                .context("starting the Windows speech engine")?;
            let opened = match device {
                // SAPI lists each recording device as an audio input token named after its endpoint ID.
                Some(id) => {
                    let token: ISpObjectToken = CoCreateInstance(&SpObjectToken, None, CLSCTX_ALL)?;
                    token
                        .SetId(
                            PCWSTR::null(),
                            &HSTRING::from(format!("{AUDIO_INPUT_TOKENS}{id}")),
                            false,
                        )
                        .context("finding the microphone in the speech engine")?;
                    recognizer.SetInput(&token, true)
                }
                // An audio input object with no device chosen follows the Windows default.
                None => {
                    let audio: ISpMMSysAudio = CoCreateInstance(&SpMMAudioIn, None, CLSCTX_ALL)?;
                    recognizer.SetInput(&audio, true)
                }
            };
            opened.with_context(|| format!("opening {device_name} for speech"))?;
            let context = recognizer
                .CreateRecoContext()
                .context("no Windows speech recognizer is installed for this language")?;
            let interest = (1u64 << SPEI_RECOGNITION.0) | EVENT_FLAG_CHECK;
            context
                .SetInterest(interest, interest)
                .context("subscribing to speech events")?;
            context
                .SetNotifyWin32Event()
                .context("subscribing to speech events")?;
            let event = context.GetNotifyEventHandle();

            let grammar = context
                .CreateGrammar(PHRASE_GRAMMAR)
                .context("creating the grammar")?;
            let mut rule = SPSTATEHANDLE::default();
            grammar
                .GetRule(
                    PCWSTR::null(),
                    1,
                    (SPRAF_TopLevel.0 | SPRAF_Active.0) as u32,
                    true,
                    &mut rule,
                )
                .context("creating the phrase rule")?;
            for (phrase, _) in phrases {
                // A null target state ends the rule; spaces split the phrase into a word sequence.
                grammar
                    .AddWordTransition(
                        rule,
                        SPSTATEHANDLE::default(),
                        &HSTRING::from(phrase.as_str()),
                        w!(" "),
                        SPWT_LEXICAL,
                        1.0,
                        std::ptr::null(),
                    )
                    .with_context(|| format!("adding the phrase \"{phrase}\""))?;
            }
            grammar.Commit(0).context("compiling the phrases")?;
            grammar
                .SetRuleState(PCWSTR::null(), std::ptr::null_mut(), SPRS_ACTIVE)
                .context("activating the phrases")?;

            let dictation = context
                .CreateGrammar(DICTATION_GRAMMAR)
                .context("creating the dictation grammar")?;
            dictation
                .LoadDictation(PCWSTR::null(), SPLO_STATIC)
                .context("loading dictation")?;
            dictation
                .SetDictationState(SPRS_ACTIVE)
                .context("activating dictation")?;
            Ok(Self {
                _grammar: grammar,
                _dictation: dictation,
                context,
                _recognizer: recognizer,
                event,
                device_name,
            })
        }
    }

    /// Handles recognitions until a stop request; returns an error if the engine fails.
    fn run(
        &self,
        phrases: &[Phrase],
        main_thread: u32,
        stop: &Receiver<()>,
        heard: &Mutex<Option<HeardPhrase>>,
    ) -> Result<()> {
        loop {
            match stop.try_recv() {
                Ok(()) | Err(TryRecvError::Disconnected) => return Ok(()),
                Err(TryRecvError::Empty) => {}
            }
            if unsafe { WaitForSingleObject(self.event, POLL_INTERVAL_MS) } != WAIT_OBJECT_0 {
                continue;
            }
            while let Some(result) = self.next_recognition()? {
                self.handle(&result, phrases, main_thread, heard)?;
            }
        }
    }

    fn next_recognition(&self) -> Result<Option<ISpRecoResult>> {
        loop {
            let mut event = SPEVENT::default();
            let mut fetched = 0u32;
            unsafe { self.context.GetEvents(1, &mut event, &mut fetched) }
                .context("reading speech events")?;
            if fetched == 0 {
                return Ok(None);
            }
            let id = event._bitfield & 0xffff;
            let lparam_type = (event._bitfield >> 16) & 0xffff;
            if lparam_type == SPET_LPARAM_IS_OBJECT.0 && event.lParam.0 != 0 {
                // The event owns one reference to the result; taking it releases it on drop.
                let result = unsafe { ISpRecoResult::from_raw(event.lParam.0 as *mut _) };
                if id == SPEI_RECOGNITION.0 {
                    return Ok(Some(result));
                }
            }
        }
    }

    fn handle(
        &self,
        result: &ISpRecoResult,
        phrases: &[Phrase],
        main_thread: u32,
        heard: &Mutex<Option<HeardPhrase>>,
    ) -> Result<()> {
        let (text, confidence, grammar) = unsafe {
            let mut text = PWSTR::null();
            result.GetText(WHOLE_PHRASE, WHOLE_PHRASE, true, &mut text, None)?;
            let recognized = text.to_string().unwrap_or_default();
            CoTaskMemFree(Some(text.0 as _));
            let phrase = result.GetPhrase()?;
            let confidence = (*phrase).Base.Rule.Confidence;
            let grammar = (*phrase).Base.ullGrammarID;
            CoTaskMemFree(Some(phrase as _));
            (normalize(&recognized), confidence, grammar)
        };
        let seconds = phrases
            .iter()
            .find(|(phrase, _)| *phrase == text)
            .map(|(_, seconds)| *seconds);
        // Dictation that isn't one of the phrases is ordinary speech; it isn't logged either.
        if grammar != PHRASE_GRAMMAR && seconds.is_none() {
            return Ok(());
        }
        let accepted = confidence > LOW_CONFIDENCE;
        let now = local_time();
        *heard.lock().unwrap() = Some(HeardPhrase {
            text: text.clone(),
            accepted,
            at: format!("{:02}:{:02}:{:02}", now.wHour, now.wMinute, now.wSecond),
        });
        log(&format!(
            "voice: heard \"{text}\" ({} confidence){}",
            match confidence {
                1 => "high",
                0 => "normal",
                _ => "low",
            },
            if accepted { "" } else { ", ignored" }
        ));
        if accepted {
            unsafe {
                PostThreadMessageW(
                    main_thread,
                    WM_VOICE_CLIP,
                    WPARAM(seconds.unwrap_or(0) as usize),
                    LPARAM(0),
                )
            }?;
        }
        Ok(())
    }
}

fn report(error: &Mutex<Option<String>>, message: String) {
    let mut error = error.lock().unwrap();
    if error.as_deref() != Some(message.as_str()) {
        log(&format!("voice: {message}"));
        *error = Some(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrases_are_matched_ignoring_case_spacing_and_punctuation() {
        assert_eq!(normalize("  Clip   THAT "), "clip that");
        assert_eq!(normalize("Meta, clip that."), "meta clip that");
        assert_eq!(normalize("don't-clip"), "don't clip");
    }
}
