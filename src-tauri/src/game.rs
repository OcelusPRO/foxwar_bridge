//! Foxhole est-il lancé ? Lit la liste des processus de Windows, sans jamais toucher à celui du jeu.

/// Le jeu lui-même, et non `War.exe`, son lanceur.
#[cfg(windows)]
const GAME_PROCESS: &str = "War-Win64-Shipping.exe";

#[cfg(windows)]
pub fn is_running() -> bool {
    process_exists(GAME_PROCESS)
}

#[cfg(not(windows))]
pub fn is_running() -> bool {
    false
}

#[cfg(windows)]
fn process_exists(name: &str) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };

    let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    // SAFETY : `entry` annonce sa taille, et l'instantané est fermé avant de rendre la main.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut found = false;
        let mut next = Process32FirstW(snapshot, &mut entry);
        while next.is_ok() && !found {
            let length = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            found = String::from_utf16_lossy(&entry.szExeFile[..length]).eq_ignore_ascii_case(name);
            next = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
        found
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::process_exists;

    #[test]
    fn reconnait_un_processus_lance() {
        let own = std::env::current_exe().unwrap();
        assert!(process_exists(own.file_name().unwrap().to_str().unwrap()));
        assert!(!process_exists("absent-de-cette-machine.exe"));
    }
}
