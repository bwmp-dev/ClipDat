use std::fs;

use protocol::{Check, Config, Status, VideoCodec};
use windows::Win32::Media::MediaFoundation::{
    MFMediaType_Video, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_ALL, MFT_REGISTER_TYPE_INFO,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::HSTRING;

use crate::com::ComThread;
use crate::devices;
use crate::engine::codec;
use crate::video::{codec_subtype, enum_transforms, hardware_encoders};

pub fn run(config: &Config, status: &Status, voice_error: Option<String>) -> Vec<Check> {
    let _com = ComThread::mta();
    let mut checks = vec![recording(status), encoder(config.codec)];
    if config.codec != VideoCodec::H264 {
        checks.push(playback(config.codec));
    }
    checks.push(microphone_access());
    checks.extend(microphone_device(config));
    checks.push(speech(config, voice_error));
    checks.push(clips_folder(config));
    checks
}

fn check(name: &str, ok: bool, detail: impl Into<String>) -> Check {
    Check {
        name: name.into(),
        ok,
        detail: detail.into(),
    }
}

fn recording(status: &Status) -> Check {
    match (&status.error, status.recording) {
        (Some(error), _) => check("Recording", false, error.clone()),
        (None, false) => check("Recording", false, "The video pipeline isn't running."),
        (None, true) => check(
            "Recording",
            true,
            format!(
                "{} at {}×{}, {} fps",
                status.source, status.width, status.height, status.fps
            ),
        ),
    }
}

fn encoder(choice: VideoCodec) -> Check {
    let name = format!("{} encoder", choice.label());
    let others: Vec<&str> = VideoCodec::ALL
        .into_iter()
        .filter(|&c| c != choice && hardware_encoders(codec(c)).is_ok_and(|e| !e.is_empty()))
        .map(VideoCodec::label)
        .collect();
    let also = if others.is_empty() {
        String::new()
    } else {
        format!(". {} also available", others.join(" and "))
    };
    match hardware_encoders(codec(choice)) {
        Ok(encoders) if !encoders.is_empty() => {
            let found = encoders[0]
                .1
                .clone()
                .unwrap_or_else(|| "Hardware encoder".into());
            check(&name, true, format!("{found}{also}"))
        }
        Ok(_) => check(
            &name,
            false,
            format!(
                "This GPU has no hardware {} encoder; pick another codec{also}",
                choice.label()
            ),
        ),
        Err(e) => check(&name, false, format!("Couldn't list encoders: {e:#}")),
    }
}

fn playback(choice: VideoCodec) -> Check {
    let name = format!("{} playback", choice.label());
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec_subtype(codec(choice)),
    };
    let decoders = enum_transforms(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_ALL, &input, None);
    let extension = match choice {
        VideoCodec::Hevc => "HEVC Video Extensions",
        _ => "AV1 Video Extension",
    };
    match decoders {
        Ok(found) if !found.is_empty() => {
            check(&name, true, "Clips preview in ClipDat and play in Windows.")
        }
        _ => check(
            &name,
            false,
            format!(
                "Install \"{extension}\" from the Microsoft Store to preview and play these clips."
            ),
        ),
    }
}

fn microphone_access() -> Check {
    const NAME: &str = "Microphone access";
    let base = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";
    let denied = [base.to_string(), format!(r"{base}\NonPackaged")]
        .iter()
        .any(|key| registry_string(key, "Value").as_deref() == Some("Deny"));
    if denied {
        check(
            NAME,
            false,
            "Turn on Settings > Privacy & security > Microphone > \"Let desktop apps access your microphone\". Needed for the mic track and voice clipping.",
        )
    } else {
        check(NAME, true, "Desktop apps may use the microphone.")
    }
}

fn microphone_device(config: &Config) -> Option<Check> {
    const NAME: &str = "Microphone device";
    let id = config.mic_device.as_deref()?;
    Some(match devices::name_of(id) {
        Some(name) => check(NAME, true, name),
        None => check(
            NAME,
            false,
            "The chosen microphone isn't connected. Plug it in, or pick another in Audio settings.",
        ),
    })
}

fn speech(config: &Config, voice_error: Option<String>) -> Check {
    const NAME: &str = "Voice clipping";
    let engine = registry_subkey_name(r"SOFTWARE\Microsoft\Speech\Recognizers\Tokens");
    let device = match config.voice_device() {
        None => "the default microphone".to_string(),
        Some(id) => {
            devices::name_of(id).unwrap_or_else(|| "a microphone that isn't connected".into())
        }
    };
    match (engine, voice_error) {
        (None, _) => check(
            NAME,
            false,
            "No Windows speech recognizer is installed. Add the English speech pack in Settings > Time & language > Speech.",
        ),
        (Some(_), Some(error)) if config.voice_clip => check(NAME, false, error),
        (Some(_), _) if config.voice_clip => check(NAME, true, format!("Listening on {device}.")),
        (Some(_), _) => check(NAME, true, format!("Off. Would listen on {device}.")),
    }
}

/// Whether a speech recognizer token exists; returns the first one's key name.
fn registry_subkey_name(path: &str) -> Option<String> {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegEnumKeyW, RegOpenKeyExW,
    };
    unsafe {
        let mut key = HKEY::default();
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(path),
            None,
            KEY_READ,
            &mut key,
        )
        .ok()
        .ok()?;
        let mut name = [0u16; 256];
        let found = RegEnumKeyW(key, 0, Some(&mut name)).ok();
        let _ = RegCloseKey(key);
        found.ok()?;
        let length = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        Some(String::from_utf16_lossy(&name[..length]))
    }
}

fn clips_folder(config: &Config) -> Check {
    const NAME: &str = "Clips folder";
    let probe = config.clips_dir.join(".clipdat-write-test");
    let result = fs::create_dir_all(&config.clips_dir)
        .and_then(|()| fs::write(&probe, b""))
        .and_then(|()| fs::remove_file(&probe));
    match result {
        Ok(()) => check(NAME, true, config.clips_dir.display().to_string()),
        Err(e) => check(
            NAME,
            false,
            format!("Can't write to {}: {e}", config.clips_dir.display()),
        ),
    }
}

fn registry_string(key: &str, value: &str) -> Option<String> {
    let mut buffer = [0u16; 64];
    let mut size = (buffer.len() * 2) as u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(value),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
    }
    let length = (size as usize / 2).saturating_sub(1);
    Some(String::from_utf16_lossy(&buffer[..length]))
}
