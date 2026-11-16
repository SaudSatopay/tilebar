//! Synthesized key presses. A fallback only: injected input is dropped (UIPI) while an elevated
//! window is in front, and it combines with any key the user is holding.

use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_LWIN,
};

/// Taps the Windows key (opens or closes Start).
pub fn press_win() {
    tap(&[VK_LWIN]);
}

/// Presses `keys` in order, then releases them in reverse, as one `SendInput` batch.
fn tap(keys: &[VIRTUAL_KEY]) {
    let key = |vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: flags, ..Default::default() } },
    };
    let inputs: Vec<INPUT> = keys
        .iter()
        .map(|&vk| key(vk, KEYBD_EVENT_FLAGS(0)))
        .chain(keys.iter().rev().map(|&vk| key(vk, KEYEVENTF_KEYUP)))
        .collect();
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        tracing::warn!("SendInput sent {sent} of {} key events: {}", inputs.len(), windows::core::Error::from_thread());
    }
}
