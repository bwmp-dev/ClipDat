//! Live input level of a recording device, for checking the right microphone is chosen.

use std::io;

use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eConsole};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::HSTRING;

/// Peak level from 0 to 1 of `device` (an endpoint ID), or of the default microphone.
pub fn peak(device: Option<&str>) -> io::Result<f32> {
    // Each call runs on a pool thread, which may not have COM set up yet.
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let result = unsafe {
        (|| -> windows::core::Result<f32> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let endpoint = match device {
                Some(id) => enumerator.GetDevice(&HSTRING::from(id))?,
                None => enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)?,
            };
            let meter: IAudioMeterInformation = endpoint.Activate(CLSCTX_ALL, None)?;
            meter.GetPeakValue()
        })()
    };
    if initialized {
        unsafe { CoUninitialize() };
    }
    result.map_err(io::Error::from)
}
