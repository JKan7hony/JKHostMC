//! Controlar JKHostMC desde el móvil en la misma red Wi-Fi, con contraseña.
//!
//! Abre un segundo puerto en todas las interfaces con la misma interfaz, pero cada petición
//! necesita haber iniciado sesión, y las acciones que tocan el PC (abrir carpetas, cerrar
//! JKHostMC, preferencias) quedan bloqueadas desde fuera.

use std::{
    collections::HashSet,
    sync::{Mutex as StdMutex, LazyLock},
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, Method, StatusCode},
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
    Form, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use crate::{net, settings, AppState};

pub const DEFAULT_PORT: u16 = 8870;
const COOKIE: &str = "cubohost_sesion";

#[derive(Default)]
pub struct Remote {
    stop: Option<oneshot::Sender<()>>,
    pub port: Option<u16>,
    pub error: Option<String>,
    sessions: HashSet<String>,
}

pub type RemoteState = StdMutex<Remote>;

/// Intentos fallidos recientes (para frenar a quien pruebe contraseñas).
static FAILS: LazyLock<StdMutex<Vec<Instant>>> = LazyLock::new(Default::default);

fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    getrandom::getrandom(&mut b).expect("sin generador aleatorio");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn hash(salt: &str, pass: &str) -> String {
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update(pass.as_bytes());
    // Varias vueltas para que probar contraseñas sea lento.
    let mut out = h.finalize();
    for _ in 0..50_000 {
        let mut h = Sha256::new();
        h.update(out);
        h.update(salt.as_bytes());
        out = h.finalize();
    }
    out.iter().map(|x| format!("{x:02x}")).collect()
}

fn eq_ct(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn set_password(s: &mut settings::Settings, pass: &str) -> Result<()> {
    if pass.chars().count() < 6 {
        bail!("La contraseña debe tener al menos 6 caracteres");
    }
    let salt = random_hex(16);
    s.remote_hash = Some(hash(&salt, pass));
    s.remote_salt = Some(salt);
    Ok(())
}

pub fn status(app: &AppState) -> Value {
    let r = app.remote.lock().unwrap();
    let s = app.settings.lock().unwrap();
    let urls: Vec<String> = r.port.map(|p| net::lan_ips().iter().map(|ip| format!("http://{ip}:{p}")).collect()).unwrap_or_default();
    json!({
        "enabled": s.remote_enabled,
        "has_password": s.remote_hash.is_some(),
        "running": r.port.is_some(),
        "port": s.remote_port,
        "urls": urls,
        "error": r.error,
        "sessions": r.sessions.len(),
    })
}

pub fn logout_all(app: &AppState) {
    app.remote.lock().unwrap().sessions.clear();
}

pub fn stop(app: &AppState) {
    let mut r = app.remote.lock().unwrap();
    if let Some(tx) = r.stop.take() {
        let _ = tx.send(());
    }
    r.port = None;
    r.sessions.clear();
}

/// Abre (o reabre) el acceso desde la red local con la configuración guardada.
pub async fn apply(app: &AppState, api: Router) -> Result<()> {
    stop(app);
    let (enabled, port, has_pass) = {
        let s = app.settings.lock().unwrap();
        (s.remote_enabled, s.remote_port, s.remote_hash.is_some())
    };
    app.remote.lock().unwrap().error = None;
    if !enabled {
        return Ok(());
    }
    if !has_pass {
        bail!("Pon una contraseña antes de activar el acceso desde el móvil");
    }
    // JKHOSTMC_REMOTE_BIND solo para pruebas (p. ej. 127.0.0.2, sin abrir la red).
    let bind = std::env::var("JKHOSTMC_REMOTE_BIND").unwrap_or_else(|_| "0.0.0.0".into());
    let listener = match tokio::net::TcpListener::bind((bind.as_str(), port)).await {
        Ok(l) => l,
        Err(e) => {
            let msg = format!("No se pudo abrir el puerto {port}: {e}");
            app.remote.lock().unwrap().error = Some(msg.clone());
            bail!(msg);
        }
    };
    let routes = Router::new()
        .route("/login", axum::routing::get(login_page).post(login))
        .route("/logout", axum::routing::post(logout))
        .with_state(app.clone())
        .merge(api)
        .layer(axum::middleware::from_fn_with_state(app.clone(), guard));
    let (tx, rx) = oneshot::channel::<()>();
    {
        let mut r = app.remote.lock().unwrap();
        r.stop = Some(tx);
        r.port = Some(port);
    }
    tokio::spawn(async move {
        let _ = axum::serve(listener, routes)
            .with_graceful_shutdown(async { let _ = rx.await; })
            .await;
    });
    Ok(())
}

fn session_of(req: &Request) -> Option<String> {
    let c = req.headers().get(header::COOKIE)?.to_str().ok()?;
    c.split(';')
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.to_string())
}

/// Acciones que solo se permiten desde el propio PC.
fn pc_only(method: &Method, path: &str) -> bool {
    let p = path.trim_end_matches('/');
    p == "/api/quit"
        || p == "/api/open-url"
        || p.starts_with("/api/settings")
        || p.starts_with("/api/remote")
        || p.ends_with("/open")
        || p.ends_with("/backups/open")
        || p.ends_with("/friends-pack")
        || (p.starts_with("/api/tunnel") && method != Method::GET)
}

async fn guard(State(app): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if path == "/login" || path.starts_with("/fonts/") {
        return next.run(req).await;
    }
    let ok = session_of(&req).is_some_and(|t| app.remote.lock().unwrap().sessions.contains(&t));
    if !ok {
        if path.starts_with("/api/") {
            return (StatusCode::UNAUTHORIZED, axum::Json(json!({ "error": "Inicia sesión otra vez" }))).into_response();
        }
        return Redirect::to("/login").into_response();
    }
    if pc_only(req.method(), &path) {
        return (StatusCode::FORBIDDEN, axum::Json(json!({ "error": "Esto solo se puede hacer desde el PC" }))).into_response();
    }
    next.run(req).await
}

const LOGIN: &str = r#"<!doctype html><html lang="es"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>JKHostMC</title><style>
@font-face{font-family:Pixel;src:url(/fonts/pixelify.ttf)}
body{margin:0;min-height:100vh;display:grid;place-items:center;background:#16181b;color:#e8e6df;font:16px system-ui,sans-serif}
form{width:min(340px,88vw);background:#22252a;padding:28px;box-shadow:inset 0 0 0 2px #34383f,0 6px 0 #0b0c0e}
h1{font:600 30px Pixel,system-ui;margin:0 0 4px}p{color:#a5a29a;margin:0 0 18px;font-size:14px}
input{width:100%;box-sizing:border-box;padding:12px;font:inherit;background:#101113;color:inherit;border:0;box-shadow:inset 0 0 0 2px #34383f;margin-bottom:14px}
button{width:100%;padding:12px;font:600 17px Pixel,system-ui;background:#5d9e33;color:#fff;border:0;box-shadow:inset 0 -4px 0 #3c6e1f;cursor:pointer}
.e{color:#ff8b84}</style></head><body><form method="post" action="/login">
<h1>JKHostMC</h1><p>Escribe la contraseña que pusiste en Preferencias, en el PC.</p>
<!--ERR--><input type="password" name="password" autocomplete="current-password" autofocus required>
<button>Entrar</button></form></body></html>"#;

async fn login_page() -> Html<&'static str> {
    Html(LOGIN)
}

#[derive(Deserialize)]
struct LoginForm {
    password: String,
}

async fn login(State(app): State<AppState>, Form(f): Form<LoginForm>) -> Response {
    let blocked = {
        let mut fails = FAILS.lock().unwrap();
        fails.retain(|t| t.elapsed() < Duration::from_secs(300));
        fails.len() >= 8
    };
    let err = |m: &str| Html(LOGIN.replace("<!--ERR-->", &format!("<p class=\"e\">{m}</p>"))).into_response();
    if blocked {
        return err("Demasiados intentos. Espera unos minutos.");
    }
    let (salt, stored) = {
        let s = app.settings.lock().unwrap();
        (s.remote_salt.clone().unwrap_or_default(), s.remote_hash.clone().unwrap_or_default())
    };
    let pass = f.password;
    let ok = tokio::task::spawn_blocking(move || eq_ct(&hash(&salt, &pass), &stored)).await.unwrap_or(false);
    if !ok {
        FAILS.lock().unwrap().push(Instant::now());
        tokio::time::sleep(Duration::from_millis(800)).await;
        return err("Contraseña incorrecta.");
    }
    let token = random_hex(24);
    app.remote.lock().unwrap().sessions.insert(token.clone());
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, "/")
        .header(header::SET_COOKIE, format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age=2592000"))
        // Marca visible para la interfaz: oculta lo que solo se puede hacer desde el PC.
        .header(header::SET_COOKIE, "cubohost_remoto=1; Path=/; SameSite=Strict; Max-Age=2592000")
        .body(Body::empty())
        .unwrap()
}

async fn logout(State(app): State<AppState>, req: Request) -> Response {
    if let Some(t) = session_of(&req) {
        app.remote.lock().unwrap().sessions.remove(&t);
    }
    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, "/login")
        .header(header::SET_COOKIE, format!("{COOKIE}=; Path=/; Max-Age=0"))
        .header(header::SET_COOKIE, "cubohost_remoto=; Path=/; Max-Age=0")
        .body(Body::empty())
        .unwrap()
}

pub fn port_ok(p: u16) -> Result<u16> {
    (1024..=65535).contains(&p).then_some(p).context("Usa un puerto entre 1024 y 65535")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn solo_pc() {
        assert!(pc_only(&Method::POST, "/api/quit"));
        assert!(pc_only(&Method::POST, "/api/servers/x/backups/open"));
        assert!(pc_only(&Method::PUT, "/api/settings"));
        assert!(!pc_only(&Method::POST, "/api/servers/x/start"));
        assert!(!pc_only(&Method::GET, "/api/tunnel"));
        let h = hash("sal", "secreto1");
        assert!(eq_ct(&h, &hash("sal", "secreto1")));
        assert!(!eq_ct(&h, &hash("sal", "secreto2")));
    }
}
