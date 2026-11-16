//! Synthesized key presses: the notification center (Win+N) for the clock tile.
//! Its own module (not `input.rs`) so it cannot collide with the Start button's input code.

use std::mem::size_of;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_LWIN,
};

const VK_N: VIRTUAL_KEY = VIRTUAL_KEY(b'N' as u16);

/// Key down/up events for a chord: keys pressed in order, released in reverse.
fn chord(keys: &[VIRTUAL_KEY]) -> Vec<(VIRTUAL_KEY, bool)> {
    keys.iter().map(|k| (*k, true)).chain(keys.iter().rev().map(|k| (*k, false))).collect()
}

fn key_input(vk: VIRTUAL_KEY, down: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Opens the Windows notification center and calendar by sending Win+N.
pub fn press_win_n() {
    let inputs: Vec<INPUT> = chord(&[VK_LWIN, VK_N]).into_iter().map(|(vk, down)| key_input(vk, down)).collect();
    // SAFETY: `inputs` is a slice of fully initialized INPUT structs.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        tracing::warn!("press_win_n: SendInput sent {sent} of {} events", inputs.len());
    }
}

/// Opens the notification center (Win+N).
#[tauri::command]
pub fn notification_center() {
    press_win_n();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_n_presses_win_then_n_and_releases_in_reverse() {
        assert_eq!(
            chord(&[VK_LWIN, VK_N]),
            vec![(VK_LWIN, true), (VK_N, true), (VK_N, false), (VK_LWIN, false)]
        );
    }
}
