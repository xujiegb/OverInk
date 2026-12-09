#![forbid(unsafe_code)]

//! Safe physical-key injection for the focused SDL canvas on Windows/macOS.
//! SDL_TextInput remains active: the system IME owns preedit and candidates.
//! Do not use Unicode text injection for ASCII keys; it bypasses IME composition.
//!
//! Core Graphics and WinSafe send the platform's native key events.
#[cfg(target_os = "macos")]
use core_graphics::event::KeyCode;
#[cfg(target_os = "macos")]
use objc2_core_graphics::{
    CGEvent, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGPreflightPostEventAccess, CGRequestPostEventAccess,
};
#[cfg(target_os = "windows")]
use winsafe::co::VK;

#[cfg(not(test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicalKey {
    Char(char),
    Space,
    Backspace,
    Return,
    Left,
    Right,
}

// The physical QWERTY key, not the Unicode character, is what causes
// Windows TSF or macOS input methods to open and update candidate windows.
// Symbol variants are expressed as shift+physical-key rather than committing
// a precomposed character. A locale-specific non-ASCII key may still use the
// regular egui insert path when no native key is available.
fn base_key(ch: char) -> (char, bool) {
    let shifted = match ch {
        '!' => Some('1'),
        '@' => Some('2'),
        '#' => Some('3'),
        '$' => Some('4'),
        '%' => Some('5'),
        '^' => Some('6'),
        '&' => Some('7'),
        '*' => Some('8'),
        '(' => Some('9'),
        ')' => Some('0'),
        '_' => Some('-'),
        '+' => Some('='),
        '{' => Some('['),
        '}' => Some(']'),
        '|' => Some('\\'),
        ':' => Some(';'),
        '"' => Some('\''),
        '<' => Some(','),
        '>' => Some('.'),
        '?' => Some('/'),
        '~' => Some('`'),
        _ => None,
    };
    if let Some(key) = shifted {
        (key, true)
    } else {
        (ch.to_ascii_lowercase(), ch.is_ascii_uppercase())
    }
}

#[cfg(target_os = "windows")]
fn physical_code(ch: char) -> Option<VK> {
    const LETTERS: [VK; 26] = [
        VK::CHAR_A,
        VK::CHAR_B,
        VK::CHAR_C,
        VK::CHAR_D,
        VK::CHAR_E,
        VK::CHAR_F,
        VK::CHAR_G,
        VK::CHAR_H,
        VK::CHAR_I,
        VK::CHAR_J,
        VK::CHAR_K,
        VK::CHAR_L,
        VK::CHAR_M,
        VK::CHAR_N,
        VK::CHAR_O,
        VK::CHAR_P,
        VK::CHAR_Q,
        VK::CHAR_R,
        VK::CHAR_S,
        VK::CHAR_T,
        VK::CHAR_U,
        VK::CHAR_V,
        VK::CHAR_W,
        VK::CHAR_X,
        VK::CHAR_Y,
        VK::CHAR_Z,
    ];
    const DIGITS: [VK; 10] = [
        VK::CHAR_0,
        VK::CHAR_1,
        VK::CHAR_2,
        VK::CHAR_3,
        VK::CHAR_4,
        VK::CHAR_5,
        VK::CHAR_6,
        VK::CHAR_7,
        VK::CHAR_8,
        VK::CHAR_9,
    ];
    Some(match ch {
        'a'..='z' => LETTERS[(ch as u8 - b'a') as usize],
        '0'..='9' => DIGITS[(ch as u8 - b'0') as usize],
        ' ' => VK::SPACE,
        '-' => VK::OEM_MINUS,
        '=' => VK::OEM_PLUS,
        '[' => VK::OEM_4,
        ']' => VK::OEM_6,
        '\\' => VK::OEM_5,
        ';' => VK::OEM_1,
        '\'' => VK::OEM_7,
        ',' => VK::OEM_COMMA,
        '.' => VK::OEM_PERIOD,
        '/' => VK::OEM_2,
        '`' => VK::OEM_3,
        _ => return None,
    })
}

#[cfg(target_os = "macos")]
fn physical_code(ch: char) -> Option<u16> {
    match ch {
        'a' => Some(0),
        's' => Some(1),
        'd' => Some(2),
        'f' => Some(3),
        'h' => Some(4),
        'g' => Some(5),
        'z' => Some(6),
        'x' => Some(7),
        'c' => Some(8),
        'v' => Some(9),
        'b' => Some(11),
        'q' => Some(12),
        'w' => Some(13),
        'e' => Some(14),
        'r' => Some(15),
        'y' => Some(16),
        't' => Some(17),
        '1' => Some(18),
        '2' => Some(19),
        '3' => Some(20),
        '4' => Some(21),
        '6' => Some(22),
        '5' => Some(23),
        '=' => Some(24),
        '9' => Some(25),
        '7' => Some(26),
        '-' => Some(27),
        '8' => Some(28),
        '0' => Some(29),
        ']' => Some(30),
        'o' => Some(31),
        'u' => Some(32),
        '[' => Some(33),
        'i' => Some(34),
        'p' => Some(35),
        'l' => Some(37),
        'j' => Some(38),
        '\'' => Some(39),
        'k' => Some(40),
        ';' => Some(41),
        '\\' => Some(42),
        ',' => Some(43),
        '/' => Some(44),
        'n' => Some(45),
        'm' => Some(46),
        '.' => Some(47),
        '`' => Some(50),
        ' ' => Some(49),
        _ => None,
    }
}

pub fn supports_character(ch: char) -> bool {
    let (ch, _) = base_key(ch);
    physical_code(ch).is_some()
}

#[cfg(target_os = "macos")]
fn send_macos_key(key: u16, modifier: Option<(u16, CGEventFlags)>) -> Result<(), String> {
    use std::sync::Once;

    static REQUEST_ACCESS: Once = Once::new();
    if !CGPreflightPostEventAccess() {
        let mut granted = false;
        REQUEST_ACCESS.call_once(|| granted = CGRequestPostEventAccess());
        if !granted {
            return Err(
                "Allow OverInk in macOS System Settings > Privacy & Security > Accessibility"
                    .into(),
            );
        }
    }
    let source = CGEventSource::new(CGEventSourceStateID::Private)
        .ok_or("Cannot create a macOS keyboard event source")?;
    let event = |code, down, flags| {
        let event = CGEvent::new_keyboard_event(Some(&source), code, down)
            .ok_or("Cannot create a macOS keyboard event")?;
        CGEvent::set_flags(Some(&event), flags | CGEventFlags::MaskNonCoalesced);
        Ok::<_, &str>(event)
    };

    let mut flags = modifier.map_or(CGEventFlags::empty(), |(_, flags)| flags);
    if matches!(key, KeyCode::LEFT_ARROW | KeyCode::RIGHT_ARROW) {
        flags |= CGEventFlags::MaskNumericPad | CGEventFlags::MaskSecondaryFn;
    }
    let down = event(key, true, flags)?;
    let up = event(key, false, flags)?;
    let modifier = modifier
        .map(|(code, flag)| {
            Ok::<_, &str>((
                event(code, true, flag)?,
                event(code, false, CGEventFlags::empty())?,
            ))
        })
        .transpose()?;
    // Allocate the whole sequence before posting the first event so an
    // allocation failure cannot leave a modifier logically pressed.
    let post = |event: &CGEvent| CGEvent::post(CGEventTapLocation::HIDEventTap, Some(event));
    if let Some((down, _)) = &modifier {
        post(down);
    }
    post(&down);
    post(&up);
    if let Some((_, up)) = &modifier {
        post(up);
    }
    Ok(())
}

#[cfg(all(target_os = "macos", not(test)))]
pub fn send_key(action: PhysicalKey) -> Result<(), String> {
    let (key, modifier) = match action {
        PhysicalKey::Char(ch) => {
            let (base, shift) = base_key(ch);
            let key =
                physical_code(base).ok_or_else(|| format!("No physical key maps to {ch:?}"))?;
            (
                key,
                shift.then_some((KeyCode::SHIFT, CGEventFlags::MaskShift)),
            )
        }
        PhysicalKey::Space => (KeyCode::SPACE, None),
        PhysicalKey::Backspace => (KeyCode::DELETE, None),
        PhysicalKey::Return => (KeyCode::RETURN, None),
        PhysicalKey::Left => (KeyCode::LEFT_ARROW, None),
        PhysicalKey::Right => (KeyCode::RIGHT_ARROW, None),
    };
    send_macos_key(key, modifier)
}

#[cfg(target_os = "windows")]
fn send_windows_key(key: VK, modifier: Option<VK>) -> Result<(), String> {
    use winsafe::{
        HwKbMouse, KEYBDINPUT, MapVirtualKey, SendInput,
        co::{KEYEVENTF, MAPVK},
    };

    let event = |key: VK, pressed| {
        let scan = MapVirtualKey(u32::from(key.raw()), MAPVK::VK_TO_VSC_EX);
        let extended = if scan >> 8 == 0xe0 {
            KEYEVENTF::EXTENDEDKEY
        } else {
            KEYEVENTF::NoValue
        };
        let direction = if pressed {
            KEYEVENTF::NoValue
        } else {
            KEYEVENTF::KEYUP
        };
        HwKbMouse::Kb(KEYBDINPUT {
            wVk: key,
            wScan: (scan & 0xff) as u16,
            dwFlags: extended | direction,
            ..Default::default()
        })
    };
    let send = |inputs: &[HwKbMouse]| SendInput(inputs).map_err(|error| error.to_string());
    let up = event(key, false);
    if let Some(modifier) = modifier {
        send(&[event(modifier, true)])?;
    }
    let clicked = send(&[event(key, true), up]).and_then(|count| {
        if count == 2 {
            return Ok(());
        }
        if count == 1 {
            let _ = send(&[up]);
        }
        Err("Windows did not send the full keystroke".into())
    });
    let released = modifier.map_or(Ok(()), |modifier| {
        send(&[event(modifier, false)]).map(|_| ())
    });
    clicked.and(released)
}

#[cfg(all(target_os = "windows", not(test)))]
pub fn send_key(action: PhysicalKey) -> Result<(), String> {
    let (key, modifier) = match action {
        PhysicalKey::Char(ch) => {
            let (base, shift) = base_key(ch);
            let key =
                physical_code(base).ok_or_else(|| format!("No physical key maps to {ch:?}"))?;
            (key, shift.then_some(VK::SHIFT))
        }
        PhysicalKey::Space => (VK::SPACE, None),
        PhysicalKey::Backspace => (VK::BACK, None),
        PhysicalKey::Return => (VK::RETURN, None),
        PhysicalKey::Left => (VK::LEFT, None),
        PhysicalKey::Right => (VK::RIGHT, None),
    };
    send_windows_key(key, modifier)
}

/// Invoke the OS's input-source shortcut.
pub fn switch_source() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    return send_windows_key(VK::SPACE, Some(VK::LWIN));
    #[cfg(target_os = "macos")]
    send_macos_key(
        KeyCode::SPACE,
        Some((KeyCode::CONTROL, CGEventFlags::MaskControl)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qwerty_keys_are_physical_and_shift_works() {
        assert_eq!(base_key('A'), ('a', true));
        assert_eq!(base_key('a'), ('a', false));
        assert_eq!(base_key('?'), ('/', true));
        assert_eq!(base_key('!'), ('1', true));
        for key in ['a', 'z', '0', '9', '/', ';', '!', '?'] {
            assert!(supports_character(key), "Missing physical mapping: {key}");
        }
        assert!(!supports_character('你'));
        assert!(!supports_character('🙂'));
    }
}
