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
/// `.lnk`, id = the key its windows group by ([`pin_id`]). Pins whose id repeats are dropped.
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
    let mut pins: Vec<PinnedApp> = Vec::new();
    for link in links {
        let Some(name) = link.file_stem().map(|s| s.to_string_lossy().into_owned()) else { continue };
        let path = link.to_string_lossy().into_owned();
        let (target, aumid) = resolve_link(&link).unwrap_or_else(|e| {
            tracing::warn!("seed_pinned: could not read {name}.lnk: {e}");
            (None, None)
        });
        let id = pin_id(target.as_deref(), aumid.as_deref(), &path);
        if pins.iter().any(|p| p.id.eq_ignore_ascii_case(&id)) {
            continue;
        }
        pins.push(PinnedApp { id, name, target: LaunchTarget::Path(path) });
    }
    tracing::info!("seeded {} pinned apps from the Windows taskbar", pins.len());
    pins
}

/// A seeded pin's id, which windows group under: the shortcut's target file (lowercase; its
/// windows then match by exe path whatever AUMID they set), else the shortcut's AUMID (shell
/// targets such as File Explorer), else the shortcut's own path (lowercase).
pub fn pin_id(target_path: Option<&str>, link_aumid: Option<&str>, link_path: &str) -> String {
    target_path
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .or_else(|| link_aumid.filter(|a| !a.is_empty()).map(str::to_owned))
        .unwrap_or_else(|| link_path.to_lowercase())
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
        assert_eq!(pin_id(Some(r"C:\Apps\Tool.exe"), Some("Vendor.Tool"), lnk), r"c:\apps\tool.exe");
        assert_eq!(pin_id(None, Some("Microsoft.Windows.Explorer"), lnk), "Microsoft.Windows.Explorer");
        assert_eq!(pin_id(Some(""), Some(""), lnk), r"c:\users\u\pinned\tool.lnk");
    }

    #[test]
    #[ignore = "reads this PC's pinned shortcuts; run with --ignored"]
    fn seeds_from_this_pcs_pins() {
        for p in seed_pinned() {
            println!("{} -> {}", p.name, p.id);
        }
    }
}
