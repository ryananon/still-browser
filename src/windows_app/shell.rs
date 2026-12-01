use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;

use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::core::{Interface, PCWSTR, w};

const APP_ID_TEXT: &str = "StillBrowser.Still";
pub const APP_ID: PCWSTR = w!("StillBrowser.Still");

pub fn create_shortcut(path: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    if path
        .extension()
        .is_none_or(|extension| !extension.eq_ignore_ascii_case("lnk"))
    {
        return Err("The shortcut path must end in .lnk.".into());
    }
    let exe = std::env::current_exe()?;
    let directory = exe
        .parent()
        .ok_or("Couldn't locate the Still program directory.")?;
    let encoded = |path: &std::path::Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let target = encoded(&exe);
    let working_directory = encoded(directory);
    let shortcut_path = encoded(&std::path::absolute(path)?);
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(PCWSTR(target.as_ptr()))?;
        link.SetWorkingDirectory(PCWSTR(working_directory.as_ptr()))?;
        link.SetDescription(w!("Still"))?;
        link.SetIconLocation(PCWSTR(target.as_ptr()), 0)?;
        let properties = link.cast::<IPropertyStore>()?;
        properties.SetValue(&PKEY_AppUserModel_ID, &PROPVARIANT::from(APP_ID_TEXT))?;
        properties.Commit()?;
        link.cast::<IPersistFile>()?
            .Save(PCWSTR(shortcut_path.as_ptr()), true)?;
    }
    Ok(())
}
