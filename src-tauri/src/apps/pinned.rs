//! Seeding the pinned apps from Windows' own taskbar pins (spec §5.4). After the first run the
//! list belongs to our config; we never write back to Windows' pins.

use std::path::{Path, PathBuf};

use windows::core::{Interface, HSTRING};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

use super::{prop_string, ComGuard};
use crate::config::{LaunchTarget, PinnedApp};

/// `%APPDATA%\Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar`.
pub fn pinned_folder() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(appdata).join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar"))
}

/// Windows' pinned shortcuts as our pins, sorted by name: name = file stem, target = the
/// `.lnk`, id = the key its windows group by ([`pin_id`]). Every shortcut becomes a pin, even
/// several sharing one target exe (browser profiles, PWAs, MMC snap-ins).
/// Call only on first run (`Config::pins_seeded` false and no pins yet).
pub fn seed_pinned() -> Vec<PinnedApp> {
    let Some(dir) = pinned_folder() else { return Vec::new() };
    let mut links: Vec<PathBuf> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")))
            .collect(),
        Err(e) => {
            tracing::warn!("seed_pinned: {} unreadable: {e}", dir.display());
            return Vec::new();
        }
    };
    links.sort_by_key(|p| p.file_name().map(|f| f.to_string_lossy().to_lowercase()));
    let _com = ComGuard::new();
    let infos = links.into_iter().map(|link| {
        let (target, aumid) = resolve_link(&link).unwrap_or_else(|e| {
            tracing::warn!("seed_pinned: could not read {}: {e}", link.file_name().unwrap_or_default().to_string_lossy());
            (None, None)
        });
        LinkInfo { path: link.to_string_lossy().into_owned(), target, aumid }
    });
    let pins = pins_from_links(infos);
    tracing::info!("seeded {} pinned apps from the Windows taskbar", pins.len());
    pins
}

/// What seeding needs from one pinned shortcut.
#[derive(Clone, Debug, Default)]
pub struct LinkInfo {
    /// The `.lnk` file.
    pub path: String,
    /// Its target file, if it has one.
    pub target: Option<String>,
    /// Its `System.AppUserModel.ID`, if set.
    pub aumid: Option<String>,
}

/// One pin per shortcut, in order, with unique ids ([`pin_id`]); none is dropped.
pub fn pins_from_links(links: impl IntoIterator<Item = LinkInfo>) -> Vec<PinnedApp> {
    let mut pins: Vec<PinnedApp> = Vec::new();
    for link in links {
        let Some(name) = Path::new(&link.path).file_stem().map(|s| s.to_string_lossy().into_owned()) else { continue };
        let taken: Vec<&str> = pins.iter().map(|p| p.id.as_str()).collect();
        let id = pin_id(link.target.as_deref(), link.aumid.as_deref(), &link.path, &taken);
        pins.push(PinnedApp { id, name, target: LaunchTarget::Path(link.path) });
    }
    pins
}

/// A seeded pin's id, which windows group under: the first of these that no earlier pin
/// (`taken`) uses, case-insensitively:
/// 1. the shortcut's target file, lowercase (its windows then match by exe path whatever AUMID
///    they set);
/// 2. the shortcut's AUMID (shell targets such as File Explorer, and the second and later
///    shortcuts to one exe: browser profiles, PWAs, whose windows carry that AUMID);
/// 3. the shortcut's own path, lowercase, which is unique per shortcut (a `#n` suffix only in
///    the degenerate case that an earlier id already equals it).
pub fn pin_id(target_path: Option<&str>, link_aumid: Option<&str>, link_path: &str, taken: &[&str]) -> String {
    let free = |c: &str| !taken.iter().any(|t| t.to_lowercase() == c.to_lowercase());
    let preferred = [target_path.map(str::to_lowercase), link_aumid.map(str::to_owned)];
    if let Some(id) = preferred.into_iter().flatten().find(|c| !c.is_empty() && free(c)) {
        return id;
    }
    let own = link_path.to_lowercase();
    (1..).map(|n| if n == 1 { own.clone() } else { format!("{own}#{n}") }).find(|c| free(c)).unwrap_or(own)
}

/// The shortcut's target file path (none for shell-namespace targets) and its
/// `System.AppUserModel.ID`. Needs COM.
pub fn resolve_link(link: &Path) -> windows::core::Result<(Option<String>, Option<String>)> {
    unsafe {
        let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        sl.cast::<IPersistFile>()?.Load(&HSTRING::from(link.as_os_str()), STGM_READ)?;
        let mut buf = [0u16; 1024];
        // S_FALSE (no file target) leaves the buffer empty.
        let target = match sl.GetPath(&mut buf, std::ptr::null_mut(), 0) {
            Ok(()) => {
                let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                Some(String::from_utf16_lossy(&buf[..n])).filter(|s| !s.is_empty())
            }
            Err(_) => None,
        };
        let aumid = sl.cast::<IPropertyStore>().ok().and_then(|s| prop_string(&s, &PKEY_AppUserModel_ID));
        Ok((target, aumid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_id_prefers_target_then_aumid_then_link_path() {
        let lnk = r"C:\Users\u\Pinned\Tool.lnk";
        assert_eq!(pin_id(Some(r"C:\Apps\Tool.exe"), Some("Vendor.Tool"), lnk, &[]), r"c:\apps\tool.exe");
        assert_eq!(pin_id(None, Some("Microsoft.Windows.Explorer"), lnk, &[]), "Microsoft.Windows.Explorer");
        assert_eq!(pin_id(Some(""), Some(""), lnk, &[]), r"c:\users\u\pinned\tool.lnk");
    }

    #[test]
    fn pin_id_skips_taken_ids_case_insensitively() {
        let lnk = r"C:\P\Tool.lnk";
        assert_eq!(pin_id(Some(r"C:\Apps\Tool.exe"), Some("Vendor.Tool"), lnk, &[r"c:\apps\TOOL.exe"]), "Vendor.Tool");
        assert_eq!(pin_id(Some(r"C:\Apps\Tool.exe"), Some("Vendor.Tool"), lnk, &[r"c:\apps\tool.exe", "vendor.tool"]), r"c:\p\tool.lnk");
        // Degenerate: even the link path is taken.
        assert_eq!(pin_id(None, None, lnk, &[r"c:\p\tool.lnk"]), r"c:\p\tool.lnk#2");
    }

    fn link(path: &str, target: Option<&str>, aumid: Option<&str>) -> LinkInfo {
        LinkInfo { path: path.into(), target: target.map(Into::into), aumid: aumid.map(Into::into) }
    }
    fn ids(pins: &[PinnedApp]) -> Vec<&str> {
        pins.iter().map(|p| p.id.as_str()).collect()
    }

    #[test]
    fn shortcuts_sharing_a_target_with_different_aumids_become_separate_pins() {
        // A browser and one of its profiles (or two PWAs through one proxy exe).
        let chrome = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
        let pins = pins_from_links([
            link(r"C:\P\Google Chrome.lnk", Some(chrome), Some("Chrome")),
            link(r"C:\P\Work Chrome.lnk", Some(chrome), Some("Chrome.UserData.Profile1")),
        ]);
        assert_eq!(ids(&pins), vec![chrome.to_lowercase().as_str(), "Chrome.UserData.Profile1"]);
        assert_eq!(pins.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), vec!["Google Chrome", "Work Chrome"]);
        assert_eq!(pins[1].target, LaunchTarget::Path(r"C:\P\Work Chrome.lnk".into()));
    }

    #[test]
    fn shortcuts_sharing_a_target_without_aumids_become_separate_pins_by_link_path() {
        // Same target, same arguments, no AUMID (e.g. two MMC snap-ins): still two pins.
        let mmc = r"C:\Windows\System32\mmc.exe";
        let pins = pins_from_links([
            link(r"C:\P\Services.lnk", Some(mmc), None),
            link(r"C:\P\Event Viewer.lnk", Some(mmc), None),
            link(r"C:\P\Disks.lnk", Some(mmc), None),
        ]);
        assert_eq!(ids(&pins), vec![r"c:\windows\system32\mmc.exe", r"c:\p\event viewer.lnk", r"c:\p\disks.lnk"]);
    }

    #[test]
    fn this_pcs_shape_seeds_unchanged() {
        // No collisions: every id is the target exe, or the AUMID for a shell target.
        let pins = pins_from_links([
            link(r"C:\P\Claude.lnk", Some(r"C:\U\AnthropicClaude\claude.exe"), Some("com.squirrel.AnthropicClaude.claude")),
            link(r"C:\P\File Explorer.lnk", None, Some("Microsoft.Windows.Explorer")),
        ]);
        assert_eq!(ids(&pins), vec![r"c:\u\anthropicclaude\claude.exe", "Microsoft.Windows.Explorer"]);
    }

    #[test]
    #[ignore = "reads this PC's pinned shortcuts; run with --ignored"]
    fn seeds_from_this_pcs_pins() {
        for p in seed_pinned() {
            println!("{} -> {}", p.name, p.id);
        }
    }
}
