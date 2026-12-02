use anyhow::{Context, Result};
use protocol::AudioDevice;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, STGM_READ};

/// Active recording devices with their friendly names, e.g. "Voicemeeter Out B1 (VB-Audio Voicemeeter VAIO)".
pub fn microphones() -> Result<Vec<AudioDevice>> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let collection = enumerator
            .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
            .context("listing recording devices")?;
        let mut devices = Vec::new();
        for index in 0..collection.GetCount()? {
            let device = collection.Item(index)?;
            devices.push(AudioDevice {
                id: device.GetId()?.to_string()?,
                name: friendly_name(&device).unwrap_or_else(|| "Unnamed microphone".into()),
            });
        }
        devices.sort_by_key(|d| d.name.to_lowercase());
        Ok(devices)
    }
}

fn friendly_name(device: &IMMDevice) -> Option<String> {
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        Some(value.to_string()).filter(|name| !name.is_empty())
    }
}

/// The display name of a configured device, or `None` if it isn't connected.
pub fn name_of(endpoint_id: &str) -> Option<String> {
    microphones()
        .ok()?
        .into_iter()
        .find(|d| d.id.eq_ignore_ascii_case(endpoint_id))
        .map(|d| d.name)
}
