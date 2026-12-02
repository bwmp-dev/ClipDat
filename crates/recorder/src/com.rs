use anyhow::{Context, Result};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
};

/// Keeps COM initialised for the lifetime of the value on the current thread.
pub struct ComThread;

impl ComThread {
    pub fn mta() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .context("initialising COM")?;
        Ok(Self)
    }

    pub fn sta() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .context("initialising COM")?;
        Ok(Self)
    }
}

impl Drop for ComThread {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}
