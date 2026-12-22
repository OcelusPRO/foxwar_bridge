//! Connexion au site : OAuth 2.0, code d'autorisation + PKCE, avec retour sur une adresse locale
//! (RFC 8252, la façon recommandée de connecter une application de bureau).
//!
//! 1. On écoute sur `127.0.0.1`, port libre choisi par le système.
//! 2. On ouvre la page de connexion du site dans le navigateur. C'est le SEUL moment où il sert.
//! 3. Le navigateur revient sur notre adresse avec un code à usage unique, échangé directement avec
//!    le site contre un jeton. `code_verifier`, connu de nous seuls, rend un code intercepté inutile.
//!
//! Le jeton est gardé dans le gestionnaire d'identifiants de Windows (chiffré pour la session de
//! l'utilisateur), jamais dans les réglages en clair. Ensuite, le bridge parle seul au site.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use url::Url;

const DEFAULT_SITE: &str = "https://foxwar.net";
/// Le temps de se connecter à Discord, mot de passe et double authentification compris.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_TOKEN_LEN: usize = 512;

// ─── Adresse du site ──────────────────────────────────────────────────────────

/// Le site, ou celui de `FOXWAR_SITE_URL` (développement).
pub fn site_url() -> Url {
    std::env::var("FOXWAR_SITE_URL")
        .ok()
        .and_then(|raw| parse_site_url(&raw))
        .unwrap_or_else(|| Url::parse(DEFAULT_SITE).expect("adresse du site"))
}

/// https, ou http vers la machine locale : le jeton ne doit jamais circuler en clair sur le réseau.
fn parse_site_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw.trim()).ok()?;
    let local = matches!(url.host_str(), Some("localhost") | Some("127.0.0.1"));
    (url.scheme() == "https" || (url.scheme() == "http" && local)).then_some(url)
}

fn endpoint(path: &str) -> Url {
    let mut url = site_url();
    url.set_path(path);
    url.set_query(None);
    url
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())
}

fn unreachable_site(error: reqwest::Error) -> String {
    log::warn!("Site injoignable : {error}");
    "Foxwar ne répond pas. Vérifiez votre connexion et réessayez.".to_string()
}

// ─── Connexion ────────────────────────────────────────────────────────────────

/// 244 bits du générateur aléatoire du système, en caractères acceptés par PKCE.
fn random_secret() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

fn challenge_of(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn authorize_url(redirect_uri: &str, challenge: &str, state: &str) -> Url {
    let mut url = endpoint("/overlay/authorize");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", "foxwar-bridge")
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state);
    url
}

/// Réponse du navigateur, et de quoi lui dire comment ça s'est terminé.
struct Callback {
    /// Le code, ou `None` si la personne a refusé.
    code: Option<String>,
    reply: oneshot::Sender<bool>,
}

struct CallbackState {
    state: String,
    callbacks: mpsc::Sender<Callback>,
}

async fn on_callback(State(shared): State<Arc<CallbackState>>, Query(query): Query<HashMap<String, String>>) -> Response {
    // Une autre page qui viserait notre port ne connaît pas `state` : on l'ignore et on continue d'attendre.
    if query.get("state") != Some(&shared.state) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let (reply, outcome) = oneshot::channel();
    let code = query.get("code").cloned();
    let refused = code.is_none();
    if shared.callbacks.send(Callback { code, reply }).await.is_err() {
        return page("Connexion terminée", "Vous pouvez fermer cet onglet.");
    }
    match outcome.await {
        Ok(true) => page("Foxwar Bridge est connecté", "Vous pouvez fermer cet onglet et retourner dans Foxwar Bridge."),
        _ if refused => page("Connexion refusée", "Foxwar Bridge n'a pas été connecté. Vous pouvez fermer cet onglet."),
        _ => page("La connexion a échoué", "Retournez dans Foxwar Bridge et réessayez."),
    }
}

fn page(title: &str, text: &str) -> Response {
    let body = format!(
        "<!DOCTYPE html><html lang=\"fr\"><head><meta charset=\"utf-8\"><title>{title}</title>\
         <style>body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;\
         background:#0a0a0a;color:#d4d4d4;font-family:system-ui,sans-serif;text-align:center}}\
         h1{{color:#f59e0b;font-size:22px}}</style></head><body><main><h1>{title}</h1><p>{text}</p></main></body></html>"
    );
    // L'adresse porte le code : elle ne doit rester ni en cache, ni être transmise ailleurs.
    ([("Cache-Control", "no-store"), ("Referrer-Policy", "no-referrer")], Html(body)).into_response()
}

/// Déroule toute la connexion et enregistre le jeton. Se termine au retour du navigateur, sur
/// annulation ([cancelled]) ou après [LOGIN_TIMEOUT].
pub async fn login(cancelled: oneshot::Receiver<()>) -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("Impossible de préparer la connexion : {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let verifier = random_secret();
    let state = random_secret();

    let (callbacks, mut received) = mpsc::channel(1);
    let router = axum::Router::new()
        .route("/callback", get(on_callback))
        .with_state(Arc::new(CallbackState { state: state.clone(), callbacks }));
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move { let _ = stopped.await; })
            .await;
    });

    let result = async {
        open_in_browser(authorize_url(&redirect_uri, &challenge_of(&verifier), &state).as_str())?;
        let callback = tokio::select! {
            callback = received.recv() => callback.ok_or("La connexion a été interrompue.")?,
            _ = cancelled => return Err("Connexion annulée.".to_string()),
            _ = tokio::time::sleep(LOGIN_TIMEOUT) => return Err("La connexion a expiré. Réessayez.".to_string()),
        };
        let outcome = match &callback.code {
            Some(code) => redeem(code, &verifier, &redirect_uri).await.and_then(|token| store(&token)),
            None => Err("Vous avez refusé la connexion.".to_string()),
        };
        let _ = callback.reply.send(outcome.is_ok());
        outcome
    }
    .await;

    // Laisse partir la page de fin, sans attendre une connexion que le navigateur garderait ouverte.
    let _ = stop.send(());
    tokio::spawn(async move {
        let abort = server.abort_handle();
        if tokio::time::timeout(Duration::from_secs(5), server).await.is_err() {
            abort.abort();
        }
    });
    result
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

async fn redeem(code: &str, verifier: &str, redirect_uri: &str) -> Result<String, String> {
    let response = client()?
        .post(endpoint("/api/overlay/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", "foxwar-bridge"),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
        ])
        .send()
        .await
        .map_err(unreachable_site)?;
    if !response.status().is_success() {
        log::warn!("Échange du code refusé : {}", response.status());
        return Err("Foxwar a refusé la connexion. Réessayez.".to_string());
    }
    response.json::<TokenResponse>().await.map(|t| t.access_token).map_err(unreachable_site)
}

// ─── Compte ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all(deserialize = "camelCase"))]
pub struct Regiment {
    pub public_id: String,
    pub name: String,
    pub tag: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub username: String,
    pub regiments: Vec<Regiment>,
}

/// Le compte connecté et ses régiments. `None` si aucun compte ne l'est (ou plus).
pub async fn fetch() -> Result<Option<Account>, String> {
    let Some(token) = load() else { return Ok(None) };
    let response = client()?
        .get(endpoint("/api/overlay/me"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(unreachable_site)?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        clear();
        return Ok(None);
    }
    let response = response.error_for_status().map_err(unreachable_site)?;
    response.json().await.map(Some).map_err(unreachable_site)
}

/// Un groupe de tir que ce joueur peut voir. `guns` : ses pièces, dans l'ordre de leur numéro.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Group {
    pub uuid: String,
    pub name: String,
    pub guns: Vec<String>,
}

/// Une war room d'artillerie ouverte à ce joueur.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Room {
    pub id: i64,
    pub name: String,
    pub groups: Vec<Group>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Text {
    pub id: String,
    pub text: String,
}

/// Ce qu'un régiment partage avec ce joueur.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Choices {
    pub texts: Vec<Text>,
    pub rooms: Vec<Room>,
}

/// `None` si aucun compte n'est connecté, ou s'il n'est plus membre de ce régiment.
pub async fn choices(regiment: &str) -> Result<Option<Choices>, String> {
    let Some(token) = load() else { return Ok(None) };
    let mut url = endpoint("/api/overlay/regiments");
    url.path_segments_mut().map_err(|_| "Adresse du site invalide".to_string())?.push(regiment);
    let response = client()?.get(url).bearer_auth(token).send().await.map_err(unreachable_site)?;
    if matches!(response.status().as_u16(), 401 | 404) {
        return Ok(None);
    }
    let response = response.error_for_status().map_err(unreachable_site)?;
    response.json().await.map(Some).map_err(unreachable_site)
}

/// Oublie le compte ici, puis prévient le site que ce jeton ne sert plus.
pub async fn logout() {
    let Some(token) = load() else { return };
    clear();
    let Ok(client) = client() else { return };
    if let Err(e) = client.post(endpoint("/api/overlay/oauth/revoke")).bearer_auth(token).send().await {
        log::warn!("Jeton non révoqué sur le site : {e}");
    }
}

// ─── Gestionnaire d'identifiants de Windows ───────────────────────────────────

fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_TOKEN_LEN
        && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Une entrée par site : un essai sur un site de développement ne remplace pas le vrai compte.
#[cfg(windows)]
fn credential_name() -> Vec<u16> {
    wide(&format!("Foxwar Bridge ({})", site_url().origin().ascii_serialization()))
}

#[cfg(windows)]
pub fn load() -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::Security::Credentials::{CredFree, CredReadW, CREDENTIALW, CRED_TYPE_GENERIC};

    let target = credential_name();
    let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
    unsafe {
        CredReadW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None, &mut credential).ok()?;
        let entry = &*credential;
        let token = if entry.CredentialBlob.is_null() {
            None
        } else {
            let blob = std::slice::from_raw_parts(entry.CredentialBlob, entry.CredentialBlobSize as usize);
            String::from_utf8(blob.to_vec()).ok()
        };
        CredFree(credential as *const core::ffi::c_void);
        token.filter(|t| valid_token(t))
    }
}

#[cfg(windows)]
fn store(token: &str) -> Result<(), String> {
    use windows::core::PWSTR;
    use windows::Win32::Security::Credentials::{CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC};

    if !valid_token(token) {
        return Err("Foxwar a envoyé une réponse inattendue. Réessayez.".to_string());
    }
    let mut target = credential_name();
    let mut user = wide("Foxwar");
    let mut blob = token.as_bytes().to_vec();
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_mut_ptr()),
        UserName: PWSTR(user.as_mut_ptr()),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    unsafe { CredWriteW(&credential, 0) }.map_err(|e| format!("Windows n'a pas pu garder la connexion : {e}"))
}

#[cfg(windows)]
pub fn clear() {
    use windows::core::PCWSTR;
    use windows::Win32::Security::Credentials::{CredDeleteW, CRED_TYPE_GENERIC};

    let target = credential_name();
    let _ = unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None) };
}

#[cfg(windows)]
fn open_in_browser(url: &str) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb = wide("open");
    let file = wide(url);
    let result = unsafe {
        ShellExecuteW(None, PCWSTR(verb.as_ptr()), PCWSTR(file.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL)
    };
    // ShellExecute renvoie une valeur > 32 en cas de succès.
    if result.0 as isize > 32 { Ok(()) } else { Err("Impossible d'ouvrir votre navigateur.".to_string()) }
}

#[cfg(not(windows))]
pub fn load() -> Option<String> {
    None
}

#[cfg(not(windows))]
fn store(token: &str) -> Result<(), String> {
    let _ = valid_token(token);
    Err("Indisponible sur ce système.".to_string())
}

#[cfg(not(windows))]
pub fn clear() {}

#[cfg(not(windows))]
fn open_in_browser(_url: &str) -> Result<(), String> {
    Err("Indisponible sur ce système.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preuve_conforme_a_la_rfc_7636() {
        // Annexe B de la RFC.
        assert_eq!(
            challenge_of("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let secret = random_secret();
        assert!((43..=128).contains(&secret.len()));
        assert_ne!(secret, random_secret());
    }

    #[test]
    fn site_en_https_ou_local_seulement() {
        assert!(parse_site_url("https://foxwar.net").is_some());
        assert!(parse_site_url("http://localhost:8080").is_some());
        assert!(parse_site_url("http://foxwar.net").is_none());
        assert!(parse_site_url("http://localhost.exemple.org").is_none());
        assert!(parse_site_url("ftp://foxwar.net").is_none());
    }

    #[test]
    fn seul_un_jeton_bien_forme_est_garde() {
        assert!(valid_token("Ab3_-xyz"));
        assert!(!valid_token(""));
        assert!(!valid_token("avec espace"));
        assert!(!valid_token(&"a".repeat(600)));
    }

    /// Le navigateur ouvre d'autres connexions et d'autres pages peuvent viser le port : seule la
    /// réponse qui porte notre `state` compte, et la page dit comment la connexion s'est terminée.
    #[tokio::test]
    async fn seul_le_retour_attendu_est_pris_en_compte() {
        let (callbacks, mut received) = mpsc::channel(1);
        let shared = Arc::new(CallbackState { state: "attendu".into(), callbacks });
        let query = |pairs: &[(&str, &str)]| {
            Query(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>())
        };

        let forged = on_callback(State(shared.clone()), query(&[("state", "autre"), ("code", "x")])).await;
        assert_eq!(forged.status(), StatusCode::BAD_REQUEST);
        assert!(received.try_recv().is_err());

        let genuine = tokio::spawn(on_callback(State(shared), query(&[("state", "attendu"), ("code", "abc")])));
        let callback = received.recv().await.unwrap();
        assert_eq!(callback.code.as_deref(), Some("abc"));
        callback.reply.send(true).unwrap();
        assert_eq!(genuine.await.unwrap().status(), StatusCode::OK);
    }
}
