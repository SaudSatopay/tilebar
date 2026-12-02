//! Pins + open windows → dock items (spec §5.4). Pure: names and icons for running apps that
//! aren't pinned are filled in by the service afterwards.

use std::path::Path;

use super::{AppItem, TrackedWindow};
use crate::config::{LaunchTarget, PinnedApp};

/// Pins, then unpinned running apps in the order their first window was seen.
/// `foreground` marks the group holding that window active.
pub fn build_items(pinned: &[PinnedApp], windows: &[TrackedWindow], foreground: Option<isize>) -> Vec<AppItem> {
    groups(pinned, windows)
        .into_iter()
        .map(|g| AppItem {
            running: !g.windows.is_empty(),
            active: foreground.is_some_and(|f| g.windows.iter().any(|w| w.hwnd == f)),
            window_count: g.windows.len() as u32,
            key: g.key,
            name: g.name,
            icon: String::new(),
            pinned: g.pinned,
        })
        .collect()
}

/// The windows in the item with this `key`, in first-seen order. Same grouping as
/// [`build_items`], so a click on an item reaches exactly the windows it counts.
pub fn group_windows<'a>(pinned: &[PinnedApp], windows: &'a [TrackedWindow], key: &str) -> Vec<&'a TrackedWindow> {
    groups(pinned, windows).into_iter().find(|g| same(&g.key, key)).map(|g| g.windows).unwrap_or_default()
}

/// The key of the item holding window `hwnd` (same grouping as [`build_items`]), if it is tracked.
pub fn item_key_of(pinned: &[PinnedApp], windows: &[TrackedWindow], hwnd: isize) -> Option<String> {
    groups(pinned, windows).into_iter().find(|g| g.windows.iter().any(|w| w.hwnd == hwnd)).map(|g| g.key)
}

struct Group<'a> {
    key: String,
    name: String,
    pinned: bool,
    windows: Vec<&'a TrackedWindow>,
}

/// One group per pin (the first of any duplicate ids), in pin order; then one per unpinned
/// `app_key`, in the order its first window appears. A window joins the first pin whose key
/// equals its `app_key` exactly; only if none does, the first pin its exe path matches. So a
/// PWA or browser-profile window carrying its own pin's AUMID never lands on an earlier pin
/// that merely shares the exe.
fn groups<'a>(pinned: &[PinnedApp], windows: &'a [TrackedWindow]) -> Vec<Group<'a>> {
    let mut pins: Vec<&PinnedApp> = Vec::new();
    for p in pinned {
        if !pins.iter().any(|q| same(&q.id, &p.id)) {
            pins.push(p);
        }
    }
    let mut groups: Vec<Group<'a>> = pins
        .iter()
        .map(|p| Group { key: p.id.clone(), name: p.name.clone(), pinned: true, windows: Vec::new() })
        .collect();
    for w in windows {
        // Pin groups come first and in `pins` order, so a pin's index is its group's index.
        let at = pins
            .iter()
            .position(|p| pin_matches_key(p, w))
            .or_else(|| pins.iter().position(|p| pin_matches_exe(p, w)))
            .or_else(|| groups.iter().position(|g| !g.pinned && same(&g.key, &w.app_key)));
        match at {
            Some(i) => groups[i].windows.push(w),
            None => groups.push(Group { key: w.app_key.clone(), name: fallback_name(w), pinned: false, windows: vec![w] }),
        }
    }
    groups
}

/// Case-insensitive equality: exe paths and AUMIDs are case-insensitive on Windows.
pub(crate) fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || (!(a.is_ascii() && b.is_ascii()) && a.to_lowercase() == b.to_lowercase())
}

/// The key a pin's target maps to: the AUMID, or the lowercase path.
fn target_key(target: &LaunchTarget) -> String {
    match target {
        LaunchTarget::Path(p) => p.to_lowercase(),
        LaunchTarget::Aumid(a) => a.clone(),
    }
}

/// The pin's `id` and target key.
fn pin_keys(pin: &PinnedApp) -> [String; 2] {
    [pin.id.clone(), target_key(&pin.target)]
}

/// Exact match: the window's `app_key` (AUMID, or exe path when it has none) equals the pin's
/// `id` or target key.
fn pin_matches_key(pin: &PinnedApp, w: &TrackedWindow) -> bool {
    pin_keys(pin).iter().any(|k| same(k, &w.app_key))
}

/// Exe match: the window's exe path equals the pin's `id` or target key, or the window runs
/// from a Squirrel `app-<version>` folder next to the pinned exe.
fn pin_matches_exe(pin: &PinnedApp, w: &TrackedWindow) -> bool {
    let Some(exe) = w.exe_path.as_deref() else { return false };
    pin_keys(pin).iter().any(|k| same(k, exe) || squirrel_match(k, exe))
}

/// Squirrel installs (Discord, Claude) pin `<root>\x.exe`, a stub that starts
/// `<root>\app-<version>\x.exe`, which owns the windows.
fn squirrel_match(pinned_exe: &str, window_exe: &str) -> bool {
    let (p, w) = (Path::new(pinned_exe), Path::new(window_exe));
    let is_exe = p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe"));
    let names_match = matches!(
        (p.file_name(), w.file_name()),
        (Some(a), Some(b)) if same(&a.to_string_lossy(), &b.to_string_lossy())
    );
    let version_dir = w
        .parent()
        .filter(|d| d.file_name().is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().starts_with("app-")));
    let roots_match = match (p.parent(), version_dir.and_then(Path::parent)) {
        (Some(a), Some(b)) => !a.as_os_str().is_empty() && same(&a.to_string_lossy(), &b.to_string_lossy()),
        _ => false,
    };
    is_exe && names_match && roots_match
}

/// Until the service resolves a display name: the exe's file stem, or the AUMID.
fn fallback_name(w: &TrackedWindow) -> String {
    if !w.app_key.contains('\\') {
        return w.app_key.clone();
    }
    let path = w.exe_path.as_deref().unwrap_or(&w.app_key);
    Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| w.app_key.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(id: &str, target: LaunchTarget) -> PinnedApp {
        PinnedApp { id: id.into(), name: id.to_uppercase(), target }
    }
    fn win(hwnd: isize, app_key: &str, exe: Option<&str>) -> TrackedWindow {
        TrackedWindow { hwnd, app_key: app_key.into(), title: format!("w{hwnd}"), exe_path: exe.map(Into::into), minimized: false }
    }
    fn keys(items: &[AppItem]) -> Vec<&str> {
        items.iter().map(|i| i.key.as_str()).collect()
    }

    #[test]
    fn a_window_maps_to_the_key_of_the_item_holding_it() {
        let code = r"c:\code.exe";
        let pins = [pin("code", LaunchTarget::Path(r"C:\code.exe".into()))];
        let windows = [win(1, code, Some(code)), win(2, "Other.App", None)];
        // Under its pin: the pin's id, which the dock's icon carries.
        assert_eq!(item_key_of(&pins, &windows, 1).as_deref(), Some("code"));
        // Unpinned: its app key.
        assert_eq!(item_key_of(&pins, &windows, 2).as_deref(), Some("Other.App"));
        // Not tracked: none.
        assert_eq!(item_key_of(&pins, &windows, 3), None);
    }

    #[test]
    fn pinned_not_running_shows_without_dot() {
        let items = build_items(&[pin("code", LaunchTarget::Path(r"C:\a\code.exe".into()))], &[], None);
        assert_eq!(items.len(), 1);
        let i = &items[0];
        assert!(i.pinned && !i.running && !i.active);
        assert_eq!((i.key.as_str(), i.name.as_str(), i.window_count), ("code", "CODE", 0));
    }

    #[test]
    fn windows_group_under_pinned_app() {
        let code = r"c:\a\code.exe";
        let items = build_items(
            &[pin("code", LaunchTarget::Path(r"C:\a\code.exe".into()))],
            &[win(1, code, Some(code)), win(2, code, Some(code))],
            None,
        );
        assert_eq!(items.len(), 1);
        assert!(items[0].pinned && items[0].running);
        assert_eq!(items[0].window_count, 2);
    }

    #[test]
    fn unpinned_running_apps_follow_pins_in_first_seen_order() {
        let pins = [pin("a", LaunchTarget::Aumid("App.A".into())), pin("b", LaunchTarget::Aumid("App.B".into()))];
        let windows = [
            win(1, r"c:\x\zed.exe", Some(r"c:\x\zed.exe")),
            win(2, "App.B", None),
            win(3, r"c:\y\alpha.exe", Some(r"c:\y\alpha.exe")),
            win(4, r"c:\x\zed.exe", Some(r"c:\x\zed.exe")),
        ];
        let items = build_items(&pins, &windows, None);
        assert_eq!(keys(&items), vec!["a", "b", r"c:\x\zed.exe", r"c:\y\alpha.exe"]);
        assert_eq!(items.iter().map(|i| i.window_count).collect::<Vec<_>>(), vec![0, 1, 2, 1]);
        assert!(!items[2].pinned && items[2].running);
    }

    #[test]
    fn active_marks_foreground_group() {
        let windows = [win(1, "App.A", None), win(2, "App.B", None), win(3, "App.B", None)];
        let items = build_items(&[pin("a", LaunchTarget::Aumid("App.A".into()))], &windows, Some(3));
        assert_eq!(items.iter().map(|i| i.active).collect::<Vec<_>>(), vec![false, true]);
        let none = build_items(&[], &windows, Some(99));
        assert!(none.iter().all(|i| !i.active));
    }

    #[test]
    fn pin_matches_by_id_aumid_and_exe_path_case_insensitively() {
        // id = the app key (as seeded from a .lnk), AUMID target, and exe-path match on a window
        // that reports its own AUMID.
        let pins = [
            pin(r"c:\apps\tool.exe", LaunchTarget::Path(r"C:\Users\u\Tool.lnk".into())),
            pin("calc", LaunchTarget::Aumid("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into())),
        ];
        let windows = [
            win(1, "Vendor.Tool", Some(r"C:\Apps\Tool.exe")),
            win(2, "microsoft.windowscalculator_8wekyb3d8bbwe!app", Some(r"c:\windows\applicationframehost.exe")),
        ];
        let items = build_items(&pins, &windows, None);
        assert_eq!(keys(&items), vec![r"c:\apps\tool.exe", "calc"]);
        assert!(items.iter().all(|i| i.running && i.window_count == 1));
    }

    #[test]
    fn squirrel_app_groups_under_its_root_stub_pin() {
        // Squirrel installs (Discord, Claude): the pinned .lnk runs `<root>\app.exe`, the windows
        // belong to `<root>\app-1.2.3\app.exe`.
        let pins = [pin(r"c:\u\local\discord\discord.exe", LaunchTarget::Path(r"C:\u\Discord.lnk".into()))];
        let windows = [
            win(1, r"c:\u\local\discord\app-1.0.9\discord.exe", Some(r"C:\u\Local\Discord\app-1.0.9\Discord.exe")),
            // Same file name deeper down, or in a sibling folder: not the same app.
            win(2, r"c:\u\local\discord\a\b\discord.exe", Some(r"c:\u\local\discord\a\b\discord.exe")),
            win(3, r"c:\u\local\other\app-1\discord.exe", Some(r"c:\u\local\other\app-1\discord.exe")),
            // Only Squirrel's `app-<version>` folders count.
            win(4, r"c:\u\local\discord\packages\discord.exe", Some(r"c:\u\local\discord\packages\discord.exe")),
        ];
        let items = build_items(&pins, &windows, None);
        assert_eq!(items[0].window_count, 1);
        assert_eq!(items.len(), 4);
    }

    #[test]
    fn unpinned_names_fall_back_to_exe_stem_or_aumid() {
        let windows = [
            win(1, r"c:\x\zed.exe", Some(r"C:\X\Zed.exe")),
            win(2, "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App", Some(r"c:\p\notepad.exe")),
        ];
        let items = build_items(&[], &windows, None);
        assert_eq!(items[0].name, "Zed");
        assert_eq!(items[1].name, "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App");
        assert!(items.iter().all(|i| i.icon.is_empty()));
    }

    #[test]
    fn exact_aumid_match_on_a_later_pin_beats_an_exe_match_on_an_earlier_one() {
        // Seeded from two shortcuts to chrome.exe: the browser (id = exe) and a profile or PWA
        // (id = its AUMID, since the exe id was taken).
        let chrome = r"c:\program files\google\chrome\application\chrome.exe";
        let pins = [
            pin(chrome, LaunchTarget::Path(r"C:\P\Google Chrome.lnk".into())),
            pin("Chrome.UserData.Profile1", LaunchTarget::Path(r"C:\P\Work Chrome.lnk".into())),
        ];
        let windows = [
            // The profile's window: its own AUMID, the browser's exe.
            win(1, "Chrome.UserData.Profile1", Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe")),
            // A browser window with the browser's AUMID, and one with none (keyed by exe path).
            win(2, "Chrome", Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe")),
            win(3, chrome, Some(chrome)),
        ];
        let items = build_items(&pins, &windows, None);
        assert_eq!(keys(&items), vec![chrome, "Chrome.UserData.Profile1"]);
        assert_eq!(items.iter().map(|i| i.window_count).collect::<Vec<_>>(), vec![2, 1]);
        let hwnds = |key: &str| group_windows(&pins, &windows, key).iter().map(|w| w.hwnd).collect::<Vec<_>>();
        assert_eq!(hwnds(chrome), vec![2, 3]);
        assert_eq!(hwnds("Chrome.UserData.Profile1"), vec![1]);
    }

    #[test]
    fn duplicate_pin_ids_keep_the_first() {
        let pins = [pin("a", LaunchTarget::Aumid("App.A".into())), pin("A", LaunchTarget::Aumid("App.A2".into()))];
        assert_eq!(keys(&build_items(&pins, &[], None)), vec!["a"]);
    }

    #[test]
    fn group_windows_lists_a_keys_windows_in_order() {
        let pins = [pin("code", LaunchTarget::Path(r"C:\a\code.exe".into()))];
        let code = r"c:\a\code.exe";
        let windows = [win(5, code, Some(code)), win(6, "Other", None), win(7, code, Some(code))];
        let hwnds = |key: &str| group_windows(&pins, &windows, key).iter().map(|w| w.hwnd).collect::<Vec<_>>();
        assert_eq!(hwnds("code"), vec![5, 7]);
        assert_eq!(hwnds("Other"), vec![6]);
        assert!(hwnds("missing").is_empty());
    }
}
