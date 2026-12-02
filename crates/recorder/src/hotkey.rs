use anyhow::{Result, anyhow, bail};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

#[derive(Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub modifiers: HOT_KEY_MODIFIERS,
    pub vk: u32,
}

impl Hotkey {
    /// Parses strings such as `Alt+F10` or `Ctrl+Shift+S`.
    pub fn parse(text: &str) -> Result<Self> {
        let mut modifiers = HOT_KEY_MODIFIERS(0);
        let mut vk = None;
        for part in text.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => modifiers |= MOD_CONTROL,
                "alt" => modifiers |= MOD_ALT,
                "shift" => modifiers |= MOD_SHIFT,
                "win" => modifiers |= MOD_WIN,
                key => {
                    if vk.is_some() {
                        bail!("hotkey \"{text}\" has more than one key");
                    }
                    vk = Some(
                        key_code(key).ok_or_else(|| anyhow!("unknown key \"{part}\" in hotkey"))?,
                    );
                }
            }
        }
        let vk = vk.ok_or_else(|| anyhow!("hotkey \"{text}\" has no key"))?;
        Ok(Self { modifiers, vk })
    }
}

fn key_code(key: &str) -> Option<u32> {
    let named = match key {
        "space" => VK_SPACE,
        "home" => VK_HOME,
        "end" => VK_END,
        "insert" | "ins" => VK_INSERT,
        "delete" | "del" => VK_DELETE,
        "pageup" | "pgup" => VK_PRIOR,
        "pagedown" | "pgdn" => VK_NEXT,
        "printscreen" | "prtsc" => VK_SNAPSHOT,
        "pause" => VK_PAUSE,
        "scrolllock" => VK_SCROLL,
        _ => VIRTUAL_KEY(0),
    };
    if named.0 != 0 {
        return Some(named.0 as u32);
    }
    if let Some(n) = key.strip_prefix('f').and_then(|n| n.parse::<u16>().ok())
        && (1..=24).contains(&n)
    {
        return Some((VK_F1.0 + n - 1) as u32);
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Some(c.to_ascii_uppercase() as u32),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modifiers_and_function_key() {
        let hotkey = Hotkey::parse("Alt+F10").unwrap();
        assert_eq!(hotkey.modifiers, MOD_ALT);
        assert_eq!(hotkey.vk, VK_F10.0 as u32);
    }

    #[test]
    fn parses_letters_case_insensitively() {
        let hotkey = Hotkey::parse("ctrl + Shift + s").unwrap();
        assert_eq!(hotkey.modifiers, MOD_CONTROL | MOD_SHIFT);
        assert_eq!(hotkey.vk, 'S' as u32);
    }

    #[test]
    fn rejects_invalid_hotkeys() {
        assert!(Hotkey::parse("Alt").is_err());
        assert!(Hotkey::parse("Alt+F25").is_err());
        assert!(Hotkey::parse("A+B").is_err());
        assert!(Hotkey::parse("Ctrl+Banana").is_err());
    }
}
