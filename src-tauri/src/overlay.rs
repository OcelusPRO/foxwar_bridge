//! Overlay en jeu : une fenêtre transparente, au premier plan, qui affiche les informations du
//! régiment choisi. Tout ce que fait le joueur va au jeu, sauf pendant qu'il place ses blocs à la souris.
//!
//! Elle charge la page `/overlay/game` du site, qui suit le contenu EN DIRECT auprès du serveur avec
//! le jeton du compte ; aucun navigateur n'a besoin d'être ouvert. La page n'a aucune capacité Tauri
//! (`capabilities/default.json` se limite à la fenêtre `main`).
//!
//! Le jeu doit être en fenêtré (sans bordure) : un plein écran exclusif passe devant toute fenêtre.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tokio::sync::oneshot;
use url::Url;

use crate::game::{self, Area};
use crate::{account, AppState};

const WINDOW_LABEL: &str = "overlay";
const PAGE_PATH: &str = "/overlay/game";
/// Titres que la page se donne, seul moyen pour elle de parler au bridge (cf. `GameOverlayPage.tsx`).
/// Tout autre titre : elle n'est pas (encore) affichable.
const TITLE_READY: &str = "foxwar-overlay:ready";
const TITLE_SIGNED_OUT: &str = "foxwar-overlay:signed-out";
const TITLE_EDITING: &str = "foxwar-overlay:editing";
const TITLE_LAYOUT: &str = "foxwar-overlay:layout:";
const TITLE_DONE: &str = "foxwar-overlay:done";
/// Évènement envoyé à l'interface du bridge quand le compte change sans son intervention.
const CHANGED_EVENT: &str = "overlay://changed";

const CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// Suivi du focus et de la fenêtre du jeu : assez court pour que l'overlay semble en faire partie.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(150);
/// Vérifications sans page affichable avant de la recharger (site injoignable au lancement…).
const CHECKS_BEFORE_RELOAD: u32 = 4;

/// Fond transparent dès le premier instant, avant même que le site ait chargé ses styles.
const TRANSPARENT: &str = "document.addEventListener('DOMContentLoaded', () => {\
    const style = document.createElement('style');\
    style.textContent = 'html,body,#root{background:transparent!important}';\
    document.head.append(style);\
});";

// ─── Réglages d'affichage ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Anchor {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// `x` et `y` : distances au coin `anchor`, en pixels d'un écran de 1920×1080.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub anchor: Anchor,
    pub x: u32,
    pub y: u32,
}

/// Ce que le joueur règle à la souris, sur l'écran. La page du site met tout à l'échelle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    /// Absent : jamais déplacé, rangé avec les autres en haut à gauche.
    pub place: Option<Place>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub font: u32,
    /// Opacité du fond, de 0 à 100.
    pub background: u32,
}

impl Default for Layout {
    fn default() -> Self {
        Self { place: None, width: None, height: None, font: 18, background: 65 }
    }
}

/// Ce que le joueur choisit dans la liste du bridge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Choice {
    pub shown: bool,
    /// Pour une war room : un seul groupe de tir, ou tous ceux que le joueur peut voir.
    pub group: Option<String>,
    /// Une seule pièce du groupe, ou toutes.
    pub gun: Option<String>,
}

impl Default for Choice {
    fn default() -> Self {
        Self { shown: true, group: None, gun: None }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Block {
    #[serde(flatten)]
    pub choice: Choice,
    #[serde(flatten)]
    pub layout: Layout,
}

/// Réglages de chaque élément, sous la clé que lui donne le site : `room:<id>` ou `text:<id>`. Un
/// élément absent garde les réglages de départ.
pub type OverlayView = BTreeMap<String, Block>;

/// Réglage reçu de la page quand le joueur a déplacé ou redimensionné un bloc.
#[derive(Deserialize)]
struct LayoutChange {
    key: String,
    layout: Layout,
}

impl LayoutChange {
    fn parse(json: &str) -> Option<Self> {
        serde_json::from_str::<Self>(json)
            .ok()
            .filter(|change| change.key.starts_with("room:") || change.key.starts_with("text:"))
    }
}

// ─── État ─────────────────────────────────────────────────────────────────────

#[derive(Default)]
pub struct OverlayState {
    /// Annule la connexion en cours, s'il y en a une.
    login: Mutex<Option<oneshot::Sender<()>>>,
    ready: AtomicBool,
    /// Processus de Foxhole ; 0 s'il n'est pas lancé.
    game: AtomicU32,
    /// Le joueur place ses blocs : la fenêtre reçoit la souris.
    editing: AtomicBool,
    failed_checks: AtomicU32,
    /// Change à chaque chargement : le même lien ne ferait que déplacer la page sans la recharger.
    load: AtomicU32,
}

impl OverlayState {
    /// Vrai si l'overlay a lieu d'être : pendant le jeu, ou le temps de placer ses blocs.
    fn wanted(&self) -> bool {
        self.game_running() || self.editing.load(Ordering::Relaxed)
    }

    pub fn game_running(&self) -> bool {
        self.game().is_some()
    }

    fn game(&self) -> Option<u32> {
        Some(self.game.load(Ordering::Relaxed)).filter(|&process| process != 0)
    }

    pub fn login_pending(&self) -> bool {
        self.login.lock().unwrap().as_ref().is_some_and(|cancel| !cancel.is_closed())
    }

    /// Prépare une connexion ; une précédente restée en plan est annulée.
    pub fn begin_login(&self) -> oneshot::Receiver<()> {
        let (cancel, cancelled) = oneshot::channel();
        if let Some(previous) = self.login.lock().unwrap().replace(cancel) {
            let _ = previous.send(());
        }
        cancelled
    }

    pub fn cancel_login(&self) {
        if let Some(cancel) = self.login.lock().unwrap().take() {
            let _ = cancel.send(());
        }
    }
}

/// L'adresse à afficher, ou `None` si l'overlay n'a rien à montrer (désactivé, jeu fermé, pas de
/// compte, pas de régiment). Le jeton voyage dans le fragment, qui n'est jamais envoyé dans une requête.
fn wanted_url(app: &AppHandle) -> Option<Url> {
    let state = app.state::<AppState>();
    let (regiment, view) = {
        let settings = state.settings.read().unwrap();
        if !settings.overlay_enabled || !state.overlay.wanted() {
            return None;
        }
        (settings.overlay_regiment.clone()?, settings.overlay_view.clone())
    };
    let token = account::load()?;
    let load = state.overlay.load.load(Ordering::Relaxed);
    let editing = state.overlay.editing.load(Ordering::Relaxed);
    Some(page_url(account::site_url(), &regiment, &token, &view, editing, load))
}

fn page_url(mut site: Url, regiment: &str, token: &str, view: &OverlayView, editing: bool, load: u32) -> Url {
    let fragment = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("token", token)
        .append_pair("regiment", regiment)
        .append_pair("view", &serde_json::to_string(view).unwrap_or_default())
        .append_pair("edit", if editing { "1" } else { "0" })
        .finish();
    site.set_path(PAGE_PATH);
    site.set_query(Some(&format!("load={load}")));
    site.set_fragment(Some(&fragment));
    site
}

/// Met la fenêtre en accord avec les réglages et le compte : la crée, la recharge ou la ferme.
pub fn apply(app: &AppHandle) {
    end_editing(app);
    reload(app);
}

fn reload(app: &AppHandle) {
    let state = app.state::<AppState>();
    state.overlay.ready.store(false, Ordering::Relaxed);
    state.overlay.failed_checks.store(0, Ordering::Relaxed);
    state.overlay.load.fetch_add(1, Ordering::Relaxed);
    let window = app.get_webview_window(WINDOW_LABEL);
    let result = match (wanted_url(app), window) {
        (Some(url), Some(window)) => {
            let _ = window.hide();
            window.navigate(url)
        }
        (Some(url), None) => create_window(app, url),
        (None, Some(window)) => window.destroy(),
        (None, None) => Ok(()),
    };
    if let Err(e) = result {
        // La surveillance réessaiera.
        log::warn!("Overlay : {e}");
    }
}

/// Transmet de nouveaux réglages d'affichage à la page ouverte. Seul le fragment change : elle les
/// applique sur place, sans se recharger ni perdre sa connexion.
pub fn apply_view(app: &AppHandle) {
    let (Some(url), Some(window)) = (wanted_url(app), app.get_webview_window(WINDOW_LABEL)) else { return };
    if let Err(e) = window.navigate(url) {
        log::warn!("Overlay : {e}");
    }
}

/// Laisse le joueur déplacer et redimensionner ses blocs directement sur l'écran, jeu lancé ou non.
pub fn start_editing(app: &AppHandle) {
    let state = app.state::<AppState>();
    state.overlay.editing.store(true, Ordering::Relaxed);
    if state.overlay.ready.load(Ordering::Relaxed) {
        apply_view(app);
    } else {
        reload(app);
    }
}

/// Termine le placement, s'il est en cours : la souris revient au jeu, et le bridge à l'écran.
pub fn stop_editing(app: &AppHandle) {
    if !end_editing(app) {
        return;
    }
    if app.state::<AppState>().overlay.game_running() {
        apply_view(app);
    } else {
        reload(app);
    }
}

fn end_editing(app: &AppHandle) -> bool {
    if !app.state::<AppState>().overlay.editing.swap(false, Ordering::Relaxed) {
        return false;
    }
    if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        set_interactive(&window, false);
    }
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.unminimize();
        let _ = main.set_focus();
    }
    true
}

/// Donne la souris à la fenêtre, ou la rend au jeu. Une WebView qui ne peut pas prendre le focus ne
/// reçoit pas les vrais clics : il ne lui est permis que pendant le placement.
fn set_interactive(window: &WebviewWindow, interactive: bool) {
    let _ = window.set_ignore_cursor_events(!interactive);
    let _ = window.set_focusable(interactive);
    if interactive {
        let _ = window.set_focus();
    }
}

fn save_layout(app: &AppHandle, json: &str) {
    let Some(change) = LayoutChange::parse(json) else { return };
    let state = app.state::<AppState>();
    let mut settings = state.settings.write().unwrap();
    settings.overlay_view.entry(change.key).or_default().layout = change.layout;
    if let Err(e) = settings.save() {
        log::warn!("Overlay : {e}");
    }
}

fn create_window(app: &AppHandle, url: Url) -> tauri::Result<()> {
    let handle = app.clone();
    let mut builder = WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::External(url))
        .title("Foxwar Overlay")
        .initialization_script(TRANSPARENT)
        .on_document_title_changed(move |window, title| on_title(&handle, &window, &title))
        .transparent(true)
        .decorations(false)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        // Ne prend jamais le focus au jeu.
        .focused(false)
        .focusable(false)
        // Montrée seulement quand la page est prête et le jeu au premier plan (cf. `follow_game`).
        .visible(false);
    // Profil à part : la fenêtre principale vide le sien à chaque lancement.
    if let Ok(dir) = app.path().app_local_data_dir() {
        builder = builder.data_directory(dir.join("overlay-webview"));
    }
    let window = builder.build()?;
    window.set_ignore_cursor_events(true)?;
    Ok(())
}

fn on_title(app: &AppHandle, window: &WebviewWindow, title: &str) {
    let state = app.state::<AppState>();
    let editing = state.overlay.editing.load(Ordering::Relaxed);
    if editing {
        if let Some(json) = title.strip_prefix(TITLE_LAYOUT) {
            return save_layout(app, json);
        }
        if title == TITLE_DONE {
            // Hors de cet appel, fait par la fenêtre même que l'arrêt peut fermer.
            let app = app.clone();
            tauri::async_runtime::spawn(async move { stop_editing(&app) });
            return;
        }
    }
    let ready = title == TITLE_READY || (editing && title == TITLE_EDITING);
    state.overlay.ready.store(ready, Ordering::Relaxed);
    if ready {
        follow_game(app, window);
        // La souris n'est prise au jeu qu'une fois la page prête à la rendre (bouton « Terminé »).
        set_interactive(window, title == TITLE_EDITING);
        if title == TITLE_EDITING {
            // Le bridge s'efface : il cacherait le jeu.
            if let Some(main) = app.get_webview_window("main") {
                let _ = main.minimize();
            }
        }
        return;
    }
    let _ = window.hide();
    if title == TITLE_SIGNED_OUT {
        // Le site ne reconnaît plus ce compte (déconnecté, supprimé) : l'interface doit le dire.
        account::clear();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            apply(&app);
            let _ = app.emit_to("main", CHANGED_EVENT, ());
        });
    }
}

/// Montre l'overlay sur la fenêtre du jeu tant qu'elle a le focus, et le cache sinon. Pendant le
/// placement, il reste affiché : sur le jeu s'il est visible, sur l'écran principal sinon.
fn follow_game(app: &AppHandle, window: &WebviewWindow) {
    let state = app.state::<AppState>();
    let game = state.overlay.game();
    let area = if !state.overlay.ready.load(Ordering::Relaxed) {
        None
    } else if state.overlay.editing.load(Ordering::Relaxed) {
        game.and_then(game::window_area).or_else(|| primary_monitor(app))
    } else {
        game.and_then(game::focused_area)
    };
    let visible = window.is_visible().unwrap_or(false);
    let Some(area) = area else {
        if visible {
            let _ = window.hide();
        }
        return;
    };
    let position = PhysicalPosition::new(area.x, area.y);
    if window.outer_position().ok() != Some(position) {
        let _ = window.set_position(position);
    }
    let size = PhysicalSize::new(area.width, area.height);
    if window.inner_size().ok() != Some(size) {
        let _ = window.set_size(size);
    }
    if !visible {
        let _ = window.show();
        let _ = window.set_always_on_top(true);
    }
}

fn primary_monitor(app: &AppHandle) -> Option<Area> {
    let monitor = app.primary_monitor().ok()??;
    let (position, size) = (monitor.position(), monitor.size());
    Some(Area { x: position.x, y: position.y, width: size.width, height: size.height })
}

/// Suit le lancement, la fermeture, le focus et la fenêtre du jeu, et rattrape ce qui peut mal tourner
/// sans prévenir, comme un site injoignable au lancement. Ne parle jamais au serveur tant que la page
/// est affichée.
pub fn start_watch(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            follow_process(&app);
            let checked = Instant::now();
            while checked.elapsed() < CHECK_INTERVAL {
                tokio::time::sleep(FOLLOW_INTERVAL).await;
                if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
                    follow_game(&app, &window);
                }
            }
            reload_if_stuck(&app);
        }
    });
}

/// Ouvre l'overlay au lancement du jeu, et le ferme avec lui.
fn follow_process(app: &AppHandle) {
    let state = app.state::<AppState>();
    let process = game::process_id().unwrap_or(0);
    if state.overlay.game.swap(process, Ordering::Relaxed) == process {
        return;
    }
    if !state.overlay.editing.load(Ordering::Relaxed) {
        apply(app);
    }
    let _ = app.emit_to("main", CHANGED_EVENT, ());
}

/// Recharge une page qui n'arrive pas à s'afficher.
fn reload_if_stuck(app: &AppHandle) {
    let state = app.state::<AppState>();
    let idle = {
        let settings = state.settings.read().unwrap();
        !settings.overlay_enabled || settings.overlay_regiment.is_none() || !state.overlay.wanted()
    };
    if idle {
        return;
    }
    if state.overlay.ready.load(Ordering::Relaxed) {
        state.overlay.failed_checks.store(0, Ordering::Relaxed);
    } else if state.overlay.failed_checks.fetch_add(1, Ordering::Relaxed) + 1 >= CHECKS_BEFORE_RELOAD {
        apply(app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_jeton_reste_dans_le_fragment() {
        let site = Url::parse("https://foxwar.net").unwrap();
        let url = page_url(site, "ab12", "jeton_-1", &OverlayView::default(), false, 3);
        assert_eq!(url.query(), Some("load=3"));
        assert!(url.fragment().unwrap().starts_with("token=jeton_-1&regiment=ab12&view="));
    }

    /// Le format que lit `view.ts` côté site.
    #[test]
    fn les_reglages_gardent_leur_format() {
        let mut block = Block::default();
        block.layout.place = Some(Place { anchor: Anchor::BottomRight, x: 12, y: 0 });
        let json = serde_json::to_value(&block).unwrap();
        let expected = serde_json::json!({
            "shown": true, "group": null, "gun": null,
            "place": { "anchor": "bottom-right", "x": 12, "y": 0 }, "width": null, "height": null, "font": 18, "background": 65,
        });
        assert_eq!(json, expected);
        assert_eq!(serde_json::from_value::<Block>(json).unwrap(), block);
        assert_eq!(serde_json::from_str::<Block>("{}").unwrap(), Block::default());
    }

    #[test]
    fn seul_un_placement_compris_est_retenu() {
        let change = LayoutChange::parse(r#"{"key":"room:4","layout":{"place":null,"width":300,"height":null,"font":24}}"#).unwrap();
        assert_eq!((change.key.as_str(), change.layout.width, change.layout.font), ("room:4", Some(300), 24));
        for json in ["", r#"{"key":"room:4"}"#, r#"{"key":"autre","layout":{}}"#, r#"{"key":"room:4","layout":{"font":-1}}"#] {
            assert!(LayoutChange::parse(json).is_none(), "{json}");
        }
    }

    #[test]
    fn une_nouvelle_connexion_annule_la_precedente() {
        let state = OverlayState::default();
        let mut first = state.begin_login();
        let second = state.begin_login();
        assert!(first.try_recv().is_ok());
        assert!(state.login_pending());
        drop(second);
        assert!(!state.login_pending());
    }
}
