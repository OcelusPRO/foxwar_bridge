//! Foxhole est-il lancé, a-t-il le focus, et où est sa fenêtre ? N'interroge que Windows, sans jamais
//! ouvrir le processus du jeu.

/// Zone de l'écran, en pixels réels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[cfg(windows)]
pub use self::os::{focused_area, process_id, window_area};

#[cfg(windows)]
mod os {
    use super::Area;
    use windows::core::BOOL;
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClientRect, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    };

    /// Le jeu lui-même, et non `War.exe`, son lanceur.
    const GAME_PROCESS: &str = "War-Win64-Shipping.exe";

    /// Identifiant du processus du jeu, s'il est lancé.
    pub fn process_id() -> Option<u32> {
        find_process(GAME_PROCESS)
    }

    pub(super) fn find_process(name: &str) -> Option<u32> {
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        // SAFETY : `entry` annonce sa taille, et l'instantané est fermé avant de rendre la main.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
            let mut found = None;
            let mut next = Process32FirstW(snapshot, &mut entry);
            while next.is_ok() && found.is_none() {
                let length = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                if String::from_utf16_lossy(&entry.szExeFile[..length]).eq_ignore_ascii_case(name) {
                    found = Some(entry.th32ProcessID);
                }
                next = Process32NextW(snapshot, &mut entry);
            }
            let _ = CloseHandle(snapshot);
            found
        }
    }

    /// Où le jeu s'affiche, si c'est lui qui a le focus.
    pub fn focused_area(process: u32) -> Option<Area> {
        // SAFETY : sans argument ; la fenêtre rendue peut être nulle, `owner` et `area_of` le supportent.
        let window = unsafe { GetForegroundWindow() };
        (owner(window) == process).then(|| area_of(window)).flatten()
    }

    /// Où le jeu s'affiche, même derrière une autre fenêtre. `None` s'il est réduit.
    pub fn window_area(process: u32) -> Option<Area> {
        let mut search = Search { process, area: None };
        // SAFETY : `search` vit plus longtemps que l'énumération, qui rend la main une fois finie.
        let _ = unsafe { EnumWindows(Some(keep_largest), LPARAM(&raw mut search as isize)) };
        search.area
    }

    struct Search {
        process: u32,
        area: Option<Area>,
    }

    /// La plus grande fenêtre du jeu : il peut en avoir de petites, comme celle de son lancement.
    unsafe extern "system" fn keep_largest(window: HWND, search: LPARAM) -> BOOL {
        // SAFETY : l'adresse est celle du `Search` de `window_area`.
        let search = unsafe { &mut *(search.0 as *mut Search) };
        if owner(window) == search.process && unsafe { IsWindowVisible(window) }.as_bool() {
            let size = |area: Option<Area>| area.map_or(0, |a| u64::from(a.width) * u64::from(a.height));
            let area = area_of(window);
            if size(area) > size(search.area) {
                search.area = area;
            }
        }
        true.into()
    }

    /// Processus d'une fenêtre ; 0, qui n'est jamais celui d'un programme, si elle n'existe pas.
    fn owner(window: HWND) -> u32 {
        let mut process = 0;
        // SAFETY : `process` reçoit le résultat ; une fenêtre invalide le laisse à 0.
        unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
        process
    }

    /// L'intérieur de la fenêtre, sans sa barre de titre ni ses bords.
    fn area_of(window: HWND) -> Option<Area> {
        let mut rect = RECT::default();
        let mut origin = POINT::default();
        // SAFETY : les deux structures reçoivent les résultats ; une fenêtre invalide fait échouer l'appel.
        unsafe {
            if IsIconic(window).as_bool() || GetClientRect(window, &mut rect).is_err() {
                return None;
            }
            if !ClientToScreen(window, &mut origin).as_bool() {
                return None;
            }
        }
        let (width, height) = (u32::try_from(rect.right).ok()?, u32::try_from(rect.bottom).ok()?);
        (width > 0 && height > 0).then_some(Area { x: origin.x, y: origin.y, width, height })
    }
}

#[cfg(not(windows))]
pub fn process_id() -> Option<u32> {
    None
}

#[cfg(not(windows))]
pub fn focused_area(_process: u32) -> Option<Area> {
    None
}

#[cfg(not(windows))]
pub fn window_area(_process: u32) -> Option<Area> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::os::find_process;
    use super::{focused_area, window_area};

    #[test]
    fn reconnait_un_processus_lance() {
        let own = std::env::current_exe().unwrap();
        assert!(find_process(own.file_name().unwrap().to_str().unwrap()).is_some());
        assert_eq!(find_process("absent-de-cette-machine.exe"), None);
    }

    #[test]
    fn un_processus_sans_fenetre_n_a_pas_de_zone() {
        assert_eq!(focused_area(std::process::id()), None);
        assert_eq!(window_area(std::process::id()), None);
    }
}
