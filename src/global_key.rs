//! Глобальная горячая клавиша «воспроизведение/пауза» поверх любых окон.
//!
//! Поток использует Win32 `GetAsyncKeyState`, поэтому не зависит от фокуса
//! Echo. Бинд обновляется через mutex сразу после изменения в настройках.

#![cfg(windows)]

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[link(name = "user32")]
extern "system" {
    fn GetAsyncKeyState(vk: i32) -> i16;
}

const MOD_ALT: u32 = 0x0001;
const MOD_CONTROL: u32 = 0x0002;
const MOD_SHIFT: u32 = 0x0004;

const VK_SPACE: u32 = 0x20;
const VK_RETURN: u32 = 0x0D;
const VK_TAB: u32 = 0x09;
const VK_ESCAPE: u32 = 0x1B;
const VK_BACK: u32 = 0x08;
const VK_DELETE: u32 = 0x2E;
const VK_INSERT: u32 = 0x2D;
const VK_HOME: u32 = 0x24;
const VK_END: u32 = 0x23;
const VK_PRIOR: u32 = 0x21;
const VK_NEXT: u32 = 0x22;

#[derive(Clone)]
pub struct GlobalHotkey {
    binding: Arc<Mutex<Option<(u32, u32)>>>,
}

/// Разбирает raw-символ Slint (`event.text`) в (модификаторы, VK).
/// Модификаторы принимаются и в текстовом виде, что удобно для тестов.
pub fn parse(raw: &str) -> Option<(u32, u32)> {
    let mut mods = 0u32;
    let mut body = raw;
    loop {
        if let Some(rest) = body.strip_prefix("Ctrl+") {
            mods |= MOD_CONTROL;
            body = rest;
        } else if let Some(rest) = body.strip_prefix("Alt+") {
            mods |= MOD_ALT;
            body = rest;
        } else if let Some(rest) = body.strip_prefix("Shift+") {
            mods |= MOD_SHIFT;
            body = rest;
        } else {
            break;
        }
    }
    let vk = single_vk(body)?;
    Some((mods, vk))
}

fn single_vk(body: &str) -> Option<u32> {
    let named = match body {
        "Space" => VK_SPACE,
        "Enter" | "Return" => VK_RETURN,
        "Tab" => VK_TAB,
        "Escape" | "Esc" => VK_ESCAPE,
        "Backspace" => VK_BACK,
        "Delete" | "Del" => VK_DELETE,
        "Insert" | "Ins" => VK_INSERT,
        "Home" => VK_HOME,
        "End" => VK_END,
        "PageUp" => VK_PRIOR,
        "PageDown" => VK_NEXT,
        _ => 0,
    };
    if named != 0 { return Some(named); }
    if let Some(number) = body.strip_prefix('F').filter(|s| !s.is_empty()) {
        let n = number.parse::<u32>().ok()?;
        return (1..=24).contains(&n).then(|| 0x6f + n);
    }
    let mut chars = body.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let cp = c as u32;
    // Slint F-клавиши: F1 = 0xF704, …, F24 = 0xF71B.
    if (0xF704..=0xF71B).contains(&cp) {
        return Some(0x70 + (cp - 0xF704));
    }
    let vk = match cp {
        0x0020 => VK_SPACE,
        0x000D | 0x000A => VK_RETURN,
        0x0009 => VK_TAB,
        0x001B => VK_ESCAPE,
        0x0008 => VK_BACK,
        0xF700 => 0x26, // Up
        0xF701 => 0x28, // Down
        0xF702 => 0x25, // Left
        0xF703 => 0x27, // Right
        _ if (0x30..=0x39).contains(&cp) => cp,
        _ if (0x41..=0x5A).contains(&cp) => cp,
        _ if (0x61..=0x7A).contains(&cp) => cp - 0x20,
        // Знаки, которые Slint отдаёт как обычный символ. Их VK-коды
        // одинаковы на обычной Windows-клавиатуре независимо от раскладки.
        0x3B | 0xFF1B => 0xBA,
        0x3D | 0x2B => 0xBB,
        0x2C | 0x3C => 0xBC,
        0x2D | 0x5F => 0xBD,
        0x2E | 0x3E => 0xBE,
        0x2F | 0x3F => 0xBF,
        0x60 | 0x7E | 0x451 | 0x401 => 0xC0,
        0x5B | 0x7B | 0x445 | 0x425 => 0xDB,
        0x5C | 0x7C => 0xDC,
        0x5D | 0x7D | 0x44A | 0x42A => 0xDD,
        0x27 | 0x22 | 0x44D | 0x42D => 0xDE,
        _ => return None,
    };
    Some(vk)
}

impl GlobalHotkey {
    /// Запускает наблюдатель. callback вызывается из фонового потока.
    pub fn spawn<F>(on_pressed: F) -> Self
    where
        F: Fn() + Send + 'static,
    {
        let binding = Arc::new(Mutex::new(None));
        let observed = binding.clone();
        thread::Builder::new()
            .name("echo-global-hotkey".into())
            .spawn(move || {
                let mut was_down = false;
                let mut previous = None;
                loop {
                    let current = *observed.lock().unwrap();
                    let down = current.map_or(false, |(mods, vk)| {
                        modifiers_down(mods) && unsafe { GetAsyncKeyState(vk as i32) } < 0
                    });
                    if current == previous && down && !was_down {
                        on_pressed();
                    }
                    previous = current;
                    was_down = down;
                    thread::sleep(Duration::from_millis(12));
                }
            })
            .expect("не удалось запустить поток глобальной горячей клавиши");
        Self { binding }
    }

    pub fn set(&self, value: Option<(u32, u32)>) {
        *self.binding.lock().unwrap() = value;
    }
}

fn modifiers_down(mods: u32) -> bool {
    let pressed = |vk| unsafe { GetAsyncKeyState(vk) } < 0;
    (mods & MOD_CONTROL == 0 || pressed(0x11))
        && (mods & MOD_ALT == 0 || pressed(0x12))
        && (mods & MOD_SHIFT == 0 || pressed(0x10))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_plain_keys() {
        assert_eq!(parse(" "), Some((0, VK_SPACE)));
        assert_eq!(parse("a"), Some((0, 0x41)));
        assert_eq!(parse("!"), None);
    }

    #[test]
    fn parse_function_keys() {
        // F1 = 0xF704, F12 = 0xF70F, F24 = 0xF71B.
        assert_eq!(parse("\u{F704}"), Some((0, 0x70)));
        assert_eq!(parse("\u{F70F}"), Some((0, 0x7B)));
        assert_eq!(parse("\u{F71B}"), Some((0, 0x87)));
    }

    #[test]
    fn parse_with_modifiers() {
        assert_eq!(parse("Ctrl+Alt+F12"), Some((MOD_CONTROL | MOD_ALT, 0x7B)));
        assert_eq!(parse("Shift+Space"), Some((MOD_SHIFT, VK_SPACE)));
    }

    #[test]
    fn parse_named_and_symbol_keys() {
        assert_eq!(parse("Enter"), Some((0, VK_RETURN)));
        assert_eq!(parse("Ctrl+Delete"), Some((MOD_CONTROL, VK_DELETE)));
        assert_eq!(parse("PageUp"), Some((0, VK_PRIOR)));
        assert_eq!(parse("+"), Some((0, 0xBB)));
        assert_eq!(parse("ё"), Some((0, 0xC0)));
    }
}
