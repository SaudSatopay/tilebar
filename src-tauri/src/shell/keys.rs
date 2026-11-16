//! Synthesized key presses: the Windows key (the Start button's fallback, spec §14) and Win+N
//! (the clock tile's notification center). A fallback where one exists: injected input is
//! dropped (UIPI) while an elevated window is in front, and it combines with any key the user
//! is holding.

use std::mem::size_of;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_LWIN,
};

const VK_N: VIRTUAL_KEY = VIRTUAL_KEY(b'N' as u16);
/// An unassigned virtual key (the "menu mask" key AutoHotkey uses). Pressed before a lone Win
/// key-up, it stops Windows from reading that release as a Win tap and opening Start.
const VK_MASK: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);

/// A key event: the key, and whether it goes down (else up).
type KeyEvent = (VIRTUAL_KEY, bool);

/// Taps the Windows key (opens or closes Start).
pub fn press_win() {
    tap(&[VK_LWIN]);
}

/// Opens the Windows notification center and calendar by sending Win+N.
pub fn press_win_n() {
    tap(&[VK_LWIN, VK_N]);
}

/// Opens the notification center (Win+N).
#[tauri::command]
pub fn notification_center() {
    press_win_n();
}

/// Key down/up events for a chord: keys pressed in order, released in reverse.
fn chord(keys: &[VIRTUAL_KEY]) -> Vec<KeyEvent> {
    keys.iter().map(|k| (*k, true)).chain(keys.iter().rev().map(|k| (*k, false))).collect()
}

/// What to send after `SendInput` inserted only the first `sent` of `events` (a chord): a
/// key-up for every key that prefix pressed and didn't release, last pressed first, so no key
/// (above all the Win key) is left held. Nothing when none or all of it went in. Releasing the
/// Win key of a chord that meant more than a Win tap is masked, so it doesn't open Start.
fn missing_key_ups(events: &[KeyEvent], sent: usize) -> Vec<KeyEvent> {
    if sent == 0 || sent >= events.len() {
        return Vec::new();
    }
    let mut held: Vec<VIRTUAL_KEY> = Vec::new();
    for &(vk, down) in &events[..sent] {
        if down {
            if !held.contains(&vk) {
                held.push(vk);
            }
        } else {
            held.retain(|k| *k != vk);
        }
    }
    let lone_win_tap = events.iter().all(|(vk, _)| *vk == VK_LWIN);
    let mut out = Vec::new();
    for vk in held.into_iter().rev() {
        if vk == VK_LWIN && !lone_win_tap {
            out.extend([(VK_MASK, true), (VK_MASK, false)]);
        }
        out.push((vk, false));
    }
    out
}

fn key_input((vk, down): KeyEvent) -> INPUT {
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

/// Sends `events` as one `SendInput` batch. Returns how many went in, and the thread's last
/// error when not all of them did (read at once, before anything else can overwrite it).
fn send(events: &[KeyEvent]) -> (usize, Option<windows::core::Error>) {
    let inputs: Vec<INPUT> = events.iter().copied().map(key_input).collect();
    // SAFETY: `inputs` is a slice of fully initialized INPUT structs.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) } as usize;
    let err = (sent != inputs.len()).then(windows::core::Error::from_thread);
    (sent, err)
}

/// Presses `keys` in order, then releases them in reverse, as one batch. If only part of it
/// went in, releases whatever it left held.
fn tap(keys: &[VIRTUAL_KEY]) {
    let events = chord(keys);
    let (sent, err) = send(&events);
    let Some(err) = err else { return };
    tracing::warn!("SendInput sent {sent} of {} key events: {err}", events.len());
    let ups = missing_key_ups(&events, sent);
    if !ups.is_empty() {
        let (released, err) = send(&ups);
        match err {
            None => tracing::info!("released the {released} key event(s) the partial SendInput left pending"),
            Some(e) => tracing::error!("releasing held keys: SendInput sent {released} of {}: {e}", ups.len()),
        }
    }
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

    #[test]
    fn nothing_to_release_when_none_or_all_went_in() {
        let ev = chord(&[VK_LWIN, VK_N]);
        assert_eq!(missing_key_ups(&ev, 0), vec![]);
        assert_eq!(missing_key_ups(&ev, ev.len()), vec![]);
        assert_eq!(missing_key_ups(&chord(&[VK_LWIN]), 2), vec![]);
    }

    #[test]
    fn a_partial_win_n_releases_what_it_left_held() {
        let ev = chord(&[VK_LWIN, VK_N]);
        let masked_win_up = [(VK_MASK, true), (VK_MASK, false), (VK_LWIN, false)];
        // Only Win went down: release it (masked, so it doesn't open Start).
        assert_eq!(missing_key_ups(&ev, 1), masked_win_up.to_vec());
        // Win and N went down: N first, then Win.
        let mut both = vec![(VK_N, false)];
        both.extend(masked_win_up);
        assert_eq!(missing_key_ups(&ev, 2), both);
        // N was released already: only Win is left.
        assert_eq!(missing_key_ups(&ev, 3), masked_win_up.to_vec());
    }

    #[test]
    fn a_partial_win_tap_just_releases_win() {
        // A Win tap was meant anyway: no mask.
        assert_eq!(missing_key_ups(&chord(&[VK_LWIN]), 1), vec![(VK_LWIN, false)]);
    }
}
