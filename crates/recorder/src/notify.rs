use std::path::Path;

use anyhow::{Context, Result};
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegSetValueExW,
};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::core::{HSTRING, PCWSTR};

const APP_ID: &str = "ClipDat.Recorder";

/// Unpackaged apps can only show notifications under an app ID registered for the current user.
pub fn register() -> Result<()> {
    let key_path = HSTRING::from(format!(r"Software\Classes\AppUserModelId\{APP_ID}"));
    let mut key = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &key_path,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        )
        .ok()
        .context("registering the notification app ID")?;
        let set = |name: &str, value: &str| {
            let data: Vec<u16> = value.encode_utf16().chain([0]).collect();
            RegSetValueExW(
                key,
                &HSTRING::from(name),
                None,
                REG_SZ,
                Some(std::slice::from_raw_parts(
                    data.as_ptr().cast(),
                    data.len() * 2,
                )),
            )
            .ok()
        };
        let mut result = set("DisplayName", "ClipDat");
        // The installer places the icon next to the recorder; development builds go without.
        let icon = std::env::current_exe()?.with_file_name("clipdat.png");
        if result.is_ok() && icon.is_file() {
            result = set("IconUri", &icon.to_string_lossy());
        }
        let _ = RegCloseKey(key);
        result.context("naming the notification app ID")?;
        SetCurrentProcessExplicitAppUserModelID(PCWSTR(HSTRING::from(APP_ID).as_ptr()))?;
    }
    Ok(())
}

/// Shows "Clip saved"; clicking it opens the clip in the default player.
pub fn clip_saved(path: &Path, seconds: f32) -> Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let uri = file_uri(path);
    let xml = format!(
        r#"<toast activationType="protocol" launch="{uri}"><visual><binding template="ToastGeneric"><text>Clip saved</text><text>{name} · {seconds:.0} s</text></binding></visual><audio silent="true"/></toast>"#,
        uri = escape(&uri),
        name = escape(&name),
    );
    let document = XmlDocument::new()?;
    document.LoadXml(&HSTRING::from(xml))?;
    let toast = ToastNotification::CreateToastNotification(&document)?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)?;
    Ok(())
}

fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file:///");
    for byte in path.to_string_lossy().replace('\\', "/").bytes() {
        if byte.is_ascii_alphanumeric() || b"/:-._~".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_xml_special_characters() {
        assert_eq!(escape(r#"a&b<"c">"#), "a&amp;b&lt;&quot;c&quot;&gt;");
    }

    #[test]
    fn file_uri_percent_encodes_spaces() {
        assert_eq!(
            file_uri(Path::new(r"C:\My Clips\a#1.mp4")),
            "file:///C:/My%20Clips/a%231.mp4"
        );
    }
}
