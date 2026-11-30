//! Hotkey parsing ("Ctrl+Shift+F", "F11", "Ctrl+Comma") and matching.
//! Platforms translate their native key events into `Key` + modifier flags.
use super::config::HotkeysCfg;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// Letters (uppercase) and digits.
    Char(char),
    F(u8),
    Escape,
    Space,
    Enter,
    Tab,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Left,
    Right,
    Up,
    Down,
    PrintScreen,
    Pause,
    Comma,
    Period,
    Minus,
    Equals,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Cmd on macOS, Win on Windows.
    pub meta: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hotkey {
    pub mods: Mods,
    pub key: Key,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    Fullscreen,
    Mute,
    Stats,
    Screenshot,
    Quit,
    Settings,
    TestPattern,
    LsScaleNow,
}

fn parse_key(s: &str) -> Option<Key> {
    let u = s.trim().to_ascii_uppercase();
    Some(match u.as_str() {
        "ESC" | "ESCAPE" => Key::Escape,
        "SPACE" => Key::Space,
        "ENTER" | "RETURN" => Key::Enter,
        "TAB" => Key::Tab,
        "BACKSPACE" => Key::Backspace,
        "DEL" | "DELETE" => Key::Delete,
        "INS" | "INSERT" => Key::Insert,
        "HOME" => Key::Home,
        "END" => Key::End,
        "PGUP" | "PAGEUP" => Key::PageUp,
        "PGDN" | "PAGEDOWN" => Key::PageDown,
        "LEFT" => Key::Left,
        "RIGHT" => Key::Right,
        "UP" => Key::Up,
        "DOWN" => Key::Down,
        "PRINTSCREEN" | "PRTSC" => Key::PrintScreen,
        "PAUSE" => Key::Pause,
        "COMMA" | "," => Key::Comma,
        "PERIOD" | "." => Key::Period,
        "MINUS" | "-" => Key::Minus,
        "EQUALS" | "PLUS" | "=" => Key::Equals,
        _ => {
            if let Some(n) = u.strip_prefix('F').and_then(|n| n.parse::<u8>().ok()) {
                if (1..=24).contains(&n) {
                    return Some(Key::F(n));
                }
            }
            let mut ch = u.chars();
            match (ch.next(), ch.next()) {
                (Some(c), None) if c.is_ascii_alphanumeric() => Key::Char(c),
                _ => return None,
            }
        }
    })
}

impl Hotkey {
    pub fn parse(s: &str) -> Option<Hotkey> {
        let s = s.trim();
        if s.is_empty() {
            return None;
        }
        let mut mods = Mods::default();
        let parts: Vec<&str> = s.split('+').map(|p| p.trim()).collect();
        // Allow a literal "+" key written as "Ctrl++"? Not supported; use "Equals"/"Plus".
        let (last, rest) = parts.split_last()?;
        for m in rest {
            match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => mods.ctrl = true,
                "alt" | "option" | "opt" => mods.alt = true,
                "shift" => mods.shift = true,
                "cmd" | "command" | "win" | "super" | "meta" => mods.meta = true,
                _ => return None,
            }
        }
        Some(Hotkey { mods, key: parse_key(last)? })
    }

    pub fn display(&self) -> String {
        let mut s = String::new();
        if self.mods.ctrl {
            s.push_str("Ctrl+");
        }
        if self.mods.alt {
            s.push_str("Alt+");
        }
        if self.mods.shift {
            s.push_str("Shift+");
        }
        if self.mods.meta {
            s.push_str(if cfg!(target_os = "macos") { "Cmd+" } else { "Win+" });
        }
        let k = match self.key {
            Key::Char(c) => c.to_string(),
            Key::F(n) => format!("F{n}"),
            Key::Comma => ",".into(),
            Key::Period => ".".into(),
            Key::Minus => "-".into(),
            Key::Equals => "=".into(),
            other => format!("{other:?}"),
        };
        s.push_str(&k);
        s
    }
}

/// Parsed hotkey table built from the config.
#[derive(Clone, Debug, Default)]
pub struct HotkeyMap {
    pub entries: Vec<(Hotkey, HotkeyAction)>,
}

impl HotkeyMap {
    pub fn from_config(c: &HotkeysCfg) -> HotkeyMap {
        let table = [
            (&c.fullscreen, HotkeyAction::Fullscreen),
            (&c.mute, HotkeyAction::Mute),
            (&c.stats, HotkeyAction::Stats),
            (&c.screenshot, HotkeyAction::Screenshot),
            (&c.quit, HotkeyAction::Quit),
            (&c.settings, HotkeyAction::Settings),
            (&c.test_pattern, HotkeyAction::TestPattern),
            (&c.ls_scale_now, HotkeyAction::LsScaleNow),
        ];
        let mut entries = Vec::new();
        for (s, a) in table {
            match Hotkey::parse(s) {
                Some(h) => entries.push((h, a)),
                None if s.trim().is_empty() => {}
                None => crate::zlog!("ignoring unparseable hotkey {s:?} for {a:?}"),
            }
        }
        HotkeyMap { entries }
    }

    pub fn lookup(&self, mods: Mods, key: Key) -> Option<HotkeyAction> {
        self.entries.iter().find(|(h, _)| h.key == key && h.mods == mods).map(|(_, a)| *a)
    }

    pub fn label_for(&self, a: HotkeyAction) -> String {
        self.entries.iter().find(|(_, x)| *x == a).map(|(h, _)| h.display()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse() {
        let h = Hotkey::parse("Ctrl+Alt+S").unwrap();
        assert!(h.mods.ctrl && h.mods.alt && !h.mods.shift);
        assert_eq!(h.key, Key::Char('S'));
        assert_eq!(Hotkey::parse("f11").unwrap().key, Key::F(11));
        assert_eq!(Hotkey::parse("Ctrl+Comma").unwrap().key, Key::Comma);
        assert!(Hotkey::parse("Hyper+X").is_none());
    }
}
